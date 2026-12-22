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

//! Table and global-secondary-index definitions for the DynamoDB object-registry table.
//!
//! The index layout is declared once in [`INDEXES`]; the table creation, the attribute
//! definitions and the query planners all derive from it, so they cannot drift apart.
//!
//! Index projections are minimal on purpose: DynamoDB rewrites an index entry whenever a
//! projected attribute changes, so projecting everything would multiply every heartbeat write
//! by the number of indexes. Each index projects only what its queries filter on and return.

use crate::object_registry::repository::{RepositoryError, RepositoryResult};
use aws_sdk_dynamodb::{
    error::ProvideErrorMetadata,
    types::{
        AttributeDefinition, BillingMode, GlobalSecondaryIndex, KeySchemaElement, KeyType,
        Projection, ProjectionType, ScalarAttributeType, TableStatus,
    },
    Client,
};
use std::time::Duration;
use tracing::debug;

/// Interval between `describe_table` polls while the table is being created.
const ACTIVE_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// How long start-up waits for a new table to become active (creation with indexes takes
/// seconds to a minute) before failing.
const ACTIVE_TIMEOUT: Duration = Duration::from_secs(300);

/// GSI serving discover by type within one tenant and namespace.
pub(super) const TYPE_INDEX: &str = "type_index";
/// GSI serving node cascades: keyed by node first, so one query reaches every tenant (the
/// system scope) or, with the tenant and namespace as range key, a single scope.
pub(super) const NODE_INDEX: &str = "node_index";

/// Definition of one global secondary index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct IndexSpec {
    pub name: &'static str,
    pub hash: (&'static str, ScalarAttributeType),
    pub range: Option<(&'static str, ScalarAttributeType)>,
    /// Non-key attributes the index carries besides its keys and the table keys.
    pub projected: &'static [&'static str],
}

/// Every GSI of the table. Items lacking a key attribute are not indexed (sparse), which is
/// how `node_index` skips objects without a node.
///
/// Heartbeats change `last_heartbeat` and `updated_at`, which are not projected, and rewrite
/// `health_status` and `heartbeat_failure_count` with their unchanged healthy values, which
/// DynamoDB does not propagate to an index, so a heartbeat writes the base item only.
/// Stale-heartbeat queries are filtered scans for the same reason. The failure count and its
/// budget are projected into `type_index` so index reads carry the same health as `get`.
/// The registry key of an index entry is decoded from its table key (see `item::object_key`),
/// so no key attribute is projected.
pub(super) const INDEXES: [IndexSpec; 2] = [
    IndexSpec {
        name: TYPE_INDEX,
        hash: ("tenant_namespace", ScalarAttributeType::S),
        range: Some(("object_type_id", ScalarAttributeType::S)),
        projected: &[
            "registration_blob",
            "object_category",
            "node_id",
            "health_status",
            "heartbeat_failure_count",
            "max_heartbeat_failures",
        ],
    },
    IndexSpec {
        name: NODE_INDEX,
        hash: ("node_id", ScalarAttributeType::S),
        range: Some(("tenant_namespace", ScalarAttributeType::S)),
        // `object_type` and `object_category` are written only when an object registers, so serving a
        // discover by node from this index (the filter runs on the index entry; the blobs come
        // from a batch get) adds no writes to a heartbeat.
        projected: &[
            "health_status",
            "namespace",
            "object_type",
            "object_category",
        ],
    },
];

/// Attributes that must be declared for the table keys and the GSI keys, each once.
pub(super) fn attribute_definitions() -> Vec<(&'static str, ScalarAttributeType)> {
    let mut attributes = vec![
        ("pk", ScalarAttributeType::S),
        ("sk", ScalarAttributeType::S),
    ];
    for index in &INDEXES {
        for (name, kind) in std::iter::once(index.hash.clone()).chain(index.range.clone()) {
            if !attributes.iter().any(|(existing, _)| *existing == name) {
                attributes.push((name, kind));
            }
        }
    }
    attributes
}

/// Names from [`INDEXES`] absent from `existing`.
pub(super) fn missing_indexes(existing: &[String]) -> Vec<&'static str> {
    INDEXES
        .iter()
        .map(|index| index.name)
        .filter(|name| !existing.iter().any(|e| e == name))
        .collect()
}

/// Names of the indexes in `existing` (`(name, projected non-key attributes)`) that project
/// fewer attributes than [`INDEXES`] declares; reads through them would miss data.
pub(super) fn under_projected_indexes(existing: &[(String, Vec<String>)]) -> Vec<&'static str> {
    INDEXES
        .iter()
        .filter(|spec| {
            existing.iter().any(|(name, projected)| {
                name == spec.name
                    && !spec
                        .projected
                        .iter()
                        .all(|attribute| projected.iter().any(|p| p == attribute))
            })
        })
        .map(|spec| spec.name)
        .collect()
}

fn storage(err: impl ToString) -> RepositoryError {
    RepositoryError::Storage(err.to_string())
}

fn key(name: &str, key_type: KeyType) -> RepositoryResult<KeySchemaElement> {
    KeySchemaElement::builder()
        .attribute_name(name)
        .key_type(key_type)
        .build()
        .map_err(storage)
}

fn index(spec: &IndexSpec) -> RepositoryResult<GlobalSecondaryIndex> {
    let mut builder = GlobalSecondaryIndex::builder()
        .index_name(spec.name)
        .key_schema(key(spec.hash.0, KeyType::Hash)?)
        .projection(
            Projection::builder()
                .projection_type(ProjectionType::Include)
                .set_non_key_attributes(Some(
                    spec.projected.iter().map(|a| a.to_string()).collect(),
                ))
                .build(),
        );
    if let Some((range, _)) = spec.range {
        builder = builder.key_schema(key(range, KeyType::Range)?);
    }
    builder.build().map_err(storage)
}

/// Creates the table with its GSIs unless it exists and waits until it is active.
///
/// An existing table must already carry every GSI; there are no migrations, so a table
/// created by an older layout has to be dropped and recreated.
pub(super) async fn ensure_table_exists(client: &Client, table_name: &str) -> RepositoryResult<()> {
    match client.describe_table().table_name(table_name).send().await {
        Ok(described) => {
            let existing: Vec<(String, Vec<String>)> = described
                .table()
                .map(|t| {
                    t.global_secondary_indexes()
                        .iter()
                        .filter_map(|g| {
                            Some((
                                g.index_name()?.to_string(),
                                g.projection()
                                    .map(|p| p.non_key_attributes().to_vec())
                                    .unwrap_or_default(),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let names: Vec<String> = existing.iter().map(|(name, _)| name.clone()).collect();
            let missing = missing_indexes(&names);
            if !missing.is_empty() {
                return Err(storage(format!(
                    "table {table_name} lacks indexes {missing:?}; drop and recreate it"
                )));
            }
            let under_projected = under_projected_indexes(&existing);
            if !under_projected.is_empty() {
                return Err(storage(format!(
                    "table {table_name} has indexes that do not project every attribute they \
                     serve {under_projected:?}; drop and recreate it"
                )));
            }
            debug!(table_name = %table_name, "Table already exists");
            return Ok(());
        }
        Err(e) if e.code() == Some("ResourceNotFoundException") => {}
        Err(e) => return Err(storage(format!("Failed to describe table: {e}"))),
    }

    debug!(table_name = %table_name, "Creating table with GSIs");
    let mut create = client
        .create_table()
        .table_name(table_name)
        .billing_mode(BillingMode::PayPerRequest)
        .key_schema(key("pk", KeyType::Hash)?)
        .key_schema(key("sk", KeyType::Range)?);
    for (name, kind) in attribute_definitions() {
        create = create.attribute_definitions(
            AttributeDefinition::builder()
                .attribute_name(name)
                .attribute_type(kind)
                .build()
                .map_err(storage)?,
        );
    }
    for spec in &INDEXES {
        create = create.global_secondary_indexes(index(spec)?);
    }
    match create.send().await {
        Ok(_) => {}
        // Another node created it first (nodes start together); both then wait for it.
        Err(e) if e.code() == Some("ResourceInUseException") => {
            debug!(table_name = %table_name, "Table is being created by another node");
        }
        Err(e) => return Err(storage(format!("Failed to create table: {e}"))),
    }

    wait_until_active(client, table_name, ACTIVE_TIMEOUT).await?;
    debug!(table_name = %table_name, "Table created and active");
    Ok(())
}

async fn wait_until_active(
    client: &Client,
    table_name: &str,
    timeout: Duration,
) -> RepositoryResult<()> {
    poll_until_active(table_name, timeout, ACTIVE_POLL_INTERVAL, || async {
        let response = client
            .describe_table()
            .table_name(table_name)
            .send()
            .await
            .map_err(storage)?;
        Ok(response.table().and_then(|t| t.table_status()).cloned())
    })
    .await
}

/// Polls `describe` every `interval` until the table is active, failing with a connection error
/// once `timeout` has passed, so a table stuck in creation cannot hang start-up.
pub(super) async fn poll_until_active<F, Fut>(
    table_name: &str,
    timeout: Duration,
    interval: Duration,
    mut describe: F,
) -> RepositoryResult<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = RepositoryResult<Option<TableStatus>>>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        tokio::time::sleep(interval).await;
        if describe().await? == Some(TableStatus::Active) {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(RepositoryError::Connection(format!(
                "table {table_name} was not active after {timeout:?}"
            )));
        }
    }
}
