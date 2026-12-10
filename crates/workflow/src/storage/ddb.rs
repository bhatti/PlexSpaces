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

//! DynamoDB-based WorkflowStorage implementation.
//!
//! ## Purpose
//! Provides a production-grade DynamoDB backend for workflow storage
//! with proper tenant isolation, optimistic locking, and comprehensive observability.
//!
//! ## Design
//! - **Composite Partition Keys**: `{tenant_id}#{namespace}#{entity_id}` for tenant isolation
//! - **Auto-table creation**: Creates tables with proper schema on initialization
//! - **GSI for queries**: Multiple GSIs for efficient querying by status, node, etc.
//! - **Optimistic locking**: Version-based conditional writes
//! - **Strong reads**: every read of a base-table key or partition uses a strongly consistent
//!   read, because the results decide between `NotFound` and `ConcurrentUpdate`, ownership and
//!   read-your-writes. Only index queries are eventually consistent (see below).
//! - **Production-grade**: Full observability (metrics, tracing, structured logging)
//!
//! ## Table Schema
//!
//! ### workflow_definitions
//! ```text
//! Partition Key: pk = "{tenant_id}#{namespace}#{definition_id}"
//! Sort Key: sk = "DEF#{version}"
//! Attributes:
//!   - definition_id: String
//!   - version: String
//!   - name: String
//!   - tenant_namespace: String ("{tenant_id}#{namespace}", key of scope_index)
//!   - definition_order: String ("{definition_id}#{version}", sort key of scope_index)
//!   - definition_json: String (serialized WorkflowDefinition)
//!   - created_at: Number (UNIX timestamp)
//!   - updated_at: Number (UNIX timestamp)
//! ```
//!
//! One partition holds every version of a definition, so the versions of a definition
//! (`list_definition_versions`, `delete_definition` without a version) are read with a
//! strongly consistent query on the table. Definition id and version must be non-empty and
//! must not contain `#` (an empty version is accepted only by `delete_definition`, where it
//! means every version), so that `{tenant_id}#{namespace}#` identifies exactly one scope and
//! the id exactly one partition; other values are refused with `InvalidDefinition`.
//!
//! ### GSI: scope_index (definitions)
//! - Partition Key: `tenant_namespace`
//! - Sort Key: `definition_order` = "{definition_id}#{version}" (unique per version, so the
//!   order of the versions of one id never depends on how DynamoDB orders index entries with
//!   equal keys; the sort key `pk` of earlier builds did)
//! - Purpose: list the definitions of a scope (`list_definitions`) without scanning the table
//!
//! The order is (id, version) in byte order, the SQL order. It is equal BY CONSTRUCTION: a
//! definition id or version may not contain a byte below `#` (control characters, space, `!`,
//! `"`; see `require_definition_part`), so the delimiter sorts below every byte of an id and
//! `{id}#{version}` compares like `(id, version)`. There is no exception to this order.
//!
//! A GSI is eventually consistent: a definition saved a moment ago may be missing from a
//! listing. This is accepted for `list_definitions` only; every other definition read
//! (`get_definition`, `list_definition_versions`, `delete_definition`) reads the table.
//!
//! Like the SQL foreign key, `delete_definition` refuses a definition that executions still
//! reference (any status, as long as the execution item exists) with `InvalidDefinition`
//! naming the id and version; with an empty version it refuses if any version is referenced
//! and then deletes nothing. The lookup is the executions table's `definition_index`, scoped
//! to the caller's tenant and namespace, so other scopes' executions neither block nor appear
//! in the message.
//!
//! Unlike the foreign key, this is a check followed by a delete, not one atomic step, and the
//! index is eventually consistent. An execution created between the check and the delete, or
//! not yet visible in the index, can end up referencing a deleted definition; it keeps its
//! stored state, and a later `execute_from_state` of it fails with `NotFound` for the
//! definition. Closing the window would need a reference marker on every definition item
//! (updated by each create), which was rejected as too costly for the write path; creation
//! itself is safe, since it checks the definition in the same transaction as its write.
//!
//! ### workflow_executions
//! ```text
//! Partition Key: pk = "{tenant_id}#{namespace}#{execution_id}"
//! Sort Key: sk = "EXEC"
//! Attributes:
//!   - execution_id: String
//!   - definition_id: String
//!   - definition_version: String
//!   - definition_ref: String ("{tenant_id}#{namespace}#{definition_id}#{definition_version}",
//!     key of definition_index; set at creation, never changed)
//!   - status: String (PENDING, RUNNING, COMPLETED, FAILED, CANCELLED, TIMED_OUT)
//!   - current_step_id: String (optional)
//!   - input_json: String (optional)
//!   - output_json: String (optional)
//!   - error: String (optional)
//!   - node_id: String (optional)
//!   - labels: Map of String (optional; the labels given at creation)
//!   - version: Number (for optimistic locking)
//!   - last_heartbeat: Number (UNIX timestamp; set at creation and on every heartbeat)
//!   - resume_attempts: Number (takeovers counted since the last run that outlived its backoff;
//!     0 at creation, incremented by a claim, reset by a late heartbeat and by a release)
//!   - not_before: Number (UNIX timestamp, optional: the execution is neither listed as stale
//!     nor claimable before it; set by a claim, removed with the reset of the counter)
//!   - created_key: String ("{created_at, 20 digits}#{execution_id}"; sort key of status_index
//!     and node_index, never changed)
//!   - status_scope: String ("{tenant_id}#{namespace}#{STATUS}"; key of status_index)
//!   - node_owner: String ("{tenant_id}#{namespace}#{node_id}"; key of node_index; only while
//!     the execution has an owner and is not final)
//!   - recovery_shard: String ("{status}#{0..8}"; only while PENDING or RUNNING)
//!   - created_at: Number (UNIX timestamp)
//!   - started_at: Number (UNIX timestamp, optional)
//!   - completed_at: Number (UNIX timestamp, optional)
//!   - updated_at: Number (UNIX timestamp)
//! ```
//!
//! Tenant and namespace must be non-empty and must not contain `#`, the key delimiter, so that
//! `{tenant_id}#{namespace}#` identifies exactly one scope; other values are refused with
//! `PermissionDenied`.
//!
//! ### GSI: status_index
//! - Partition Key: `status_scope` = "{tenant_id}#{namespace}#{STATUS}" (rewritten by every
//!   status write; computable from the scope and the status alone, so the write needs no read)
//! - Sort Key: `created_key` = "{created_at, 20 digits}#{execution_id}" (set at creation,
//!   NEVER rewritten)
//! - Purpose: executions of a scope by status, oldest first by (creation time, id)
//!
//! ### GSI: node_index
//! - Partition Key: `node_owner` = "{tenant_id}#{namespace}#{node_id}" (sparse: set by creation
//!   with an owner and by a takeover, removed by a release AND by the status write that makes
//!   the execution final, in the same conditional UpdateItem; the node id is at most
//!   `MAX_NODE_ID_LEN` bytes so the key stays within the 2048-byte GSI partition key limit)
//! - Sort Key: `created_key` (the same immutable value)
//! - Purpose: the executions an owner currently runs (in-flight only): the node filter of
//!   `list_executions_by_status` and `release_ownership`. A heartbeat writes neither key, so a
//!   sweep that heartbeats the rows it pages over cannot loop (the sort key of earlier builds,
//!   `node_heartbeat`, was rewritten by every heartbeat). Because a final status removes the
//!   key, the partition of a node holds its running work only, not its whole history; SQL
//!   applies the same rule in its node filter.
//!
//! The status and node indexes replace `status_created` = "{status}#{time of the last status
//! write}" and `node_heartbeat` of earlier builds: the order is by
//! creation time on both backends, and the sort keys are immutable. The status partition is
//! an attribute of the item instead of a prefix of the sort key because an `UpdateItem`
//! cannot build a sort key from stored attributes (`created_at`, `execution_id`) without
//! reading the item first. Tables created by an earlier build must be recreated.
//!
//! ### Behaviour shared with the SQL backend
//! The behaviours below are the same on both backends and are checked by the shared
//! conformance suite (`crates/workflow/tests/suite/storage_scenarios.rs`): the scope and
//! definition-key validation, listings ordered by (created_at, execution id) /
//! step execution id / (definition id, version), a literal case-sensitive name prefix, a stale
//! scan limited to PENDING and RUNNING, de-duplicated status lists, labels persisted and
//! returned. Ids that take part in an ordering come from a per-instance monotonic ULID
//! generator (`MonotonicIds`), so rows created in the same second keep their creation order.
//!
//! ### Paging (all five lists; contract on the trait)
//! Every list is a `Query` reading `limit + 1` matches to learn whether another page exists.
//! Continuations are RANGE conditions on an immutable sort key (`created_key`,
//! `definition_order`, `sk`), so a cursor never names an item that must still exist. The one
//! exception is the stale scan, whose sort key (the heartbeat) is mutable by nature: its token
//! holds one key per shard query that DynamoDB itself returned. A `FilterExpression` (name
//! prefix, statuses of a node, definition id) is applied by DynamoDB after it has evaluated
//! `Limit` items, so [`query_items`] repeats the query from its `LastEvaluatedKey` until enough
//! items matched or the partition ended, but at most [`MAX_QUERY_ROUNDS`] times per call: then
//! the page is short and carries its cursor (so "a filtered page is full unless the data ended"
//! holds EXCEPT when that per-call read cap is hit). A list over several queries (one per status, one
//! per recovery shard) is read as several ordered streams and merged ([`merge`]) into the SQL
//! order. None of this has been run against DynamoDB Local.
//!
//! ### GSI: recovery_index (sparse, sharded, keys and `not_before`)
//! - Partition Key: `recovery_shard` = "{status}#{shard}", the shard being the
//!   `plexspaces_common::stable_bucket` (FNV-1a) of the execution id modulo [`RECOVERY_SHARDS`]
//! - Sort Key: `last_heartbeat`
//! - Projection: INCLUDE `not_before`
//! - Purpose: the cross-tenant stale scan reads the PENDING/RUNNING executions whose heartbeat
//!   is older than the threshold without scanning the table
//!
//! The scan query carries a FilterExpression on `not_before` (absent or not after the scan's
//! time), so a backed-off execution is dropped by DynamoDB before the table read. The filter
//! applies to what a query has read: a backed-off item still counts against the query's page
//! size and the per-call read cap, so within its backoff window (at most the configured
//! maximum, one hour by default) it stays in the head of the index and can make a page short
//! (`next` is still present, as the paging contract allows); it leaves the head when the window
//! ends or the execution is exhausted. The scan's time is the CLIENT clock here; the claim
//! re-checks `not_before` against the cutoff it is given, so a skewed scan can only be wrong
//! early or late, never wrong for a claim.
//!
//! The exhaustion of a claim is one conditional update through the status update: FAILED, the
//! reason as `error` (written through the name `#error`: `error` is a DynamoDB reserved word, and
//! the name is only sent when a reason is), and it REMOVEs `recovery_shard`, `node_owner` and
//! `node_id`. Removing `node_id` makes the heartbeat condition (`attribute_exists(node_id) AND
//! node_id = :node_id`) fail for the node that last ran the execution, so it learns on its next
//! beat (`ConcurrentUpdate`) that the execution is gone. Rejected: keeping `node_id` as "who ran
//! it" (the zombie's heartbeat would still match). Expression names that are DynamoDB reserved
//! words are always aliased (`#status`, `#name`, `#error`); no other attribute used in an
//! expression is reserved.
//!
//! The attribute `recovery_shard` exists only while an execution is PENDING or RUNNING and is
//! removed by every transition to another status, so the index holds the in-flight executions
//! only (terminal ones, the vast majority, are not indexed) and a status has
//! [`RECOVERY_SHARDS`] partitions instead of one hot one (the pattern of the journaling
//! reminders index). The stale scan queries all shards of each wanted status with bounded
//! concurrency, then reads every candidate from the table with a strongly consistent read and
//! re-checks status and staleness, because the index is eventually consistent;
//! `claim_stale_execution` re-checks them once more in its conditional write.
//!
//! ### GSI: definition_index (keys only)
//! - Partition Key: `definition_ref` = "{tenant_id}#{namespace}#{definition_id}#{definition_version}"
//! - Sort Key: `pk` (the execution's partition key, which ends with the execution id)
//! - Projection: keys only
//! - Purpose: `delete_definition` asks whether any execution runs a definition version
//!
//! Not sparse, by decision: `definition_ref` is written once when the execution is created and
//! never changed (a definition's id and version do not change), so an execution is indexed for
//! as long as its item exists, in every status, which is what the SQL foreign key enforces.
//! Executions are never deleted by this storage. Keys only, because the lookup reads one key
//! (`Limit 1`) and never the execution.
//!
//! The status, node, scope and definition indexes are eventually consistent as well, so none
//! is used on a read-your-write path.
//!
//! Tables created by an earlier build do not have these indexes or the attributes they key on
//! (pre-release: recreate them). At startup an existing table must have every index with the
//! expected keys and projection, otherwise the storage fails naming the index.
//!
//! ### step_executions
//! ```text
//! Partition Key: pk = "{tenant_id}#{namespace}#{execution_id}"
//! Sort Key: sk = "STEP#{step_execution_id}"
//! Attributes:
//!   - step_execution_id: String ("{execution_id}:{ulid}"; the execution id part lets
//!     get/complete address the item by key instead of searching the table)
//!   - execution_id: String
//!   - step_id: String
//!   - status: String (RUNNING, COMPLETED, FAILED)
//!   - input_json: String (optional)
//!   - output_json: String (optional)
//!   - error: String (optional)
//!   - attempt: Number
//!   - started_at: Number (UNIX timestamp)
//!   - completed_at: Number (UNIX timestamp, optional)
//! ```
//!
//! ### signals
//! ```text
//! Partition Key: pk = "{tenant_id}#{namespace}#{execution_id}"
//! Sort Key: sk = "SIGNAL#{escaped_signal_name}#{received_at}#{signal_id}"
//!   (the name has `%` written as `%25` and `#` as `%23`, so one name's prefix never matches
//!   another name's keys; the ULID `signal_id` keeps signals of the same second ordered)
//! Attributes:
//!   - signal_id: String
//!   - execution_id: String
//!   - signal_name: String
//!   - payload: String (JSON)
//!   - received_at: Number (UNIX timestamp)
//! ```

use super::definition_codec::validate_definition;
use super::merge::{merge, Stream, StreamOutcome};
use super::paging::{
    decode_key_groups, encode_key, malformed_token, map_page, require_token_scope,
    scoped_fields, CursorPageRequest, MAX_STALE_CURSORS, MAX_STALE_TOKEN_LEN, STALE_CURSOR_FIELDS,
};
use super::{
    is_final, is_in_flight, require_claim_decision, require_definition_part, require_filter_scope,
    require_node_id, require_scope, require_token_part, skip_unreadable,
    unreadable_row, ClaimDecision, MonotonicIds, RecoveryScope, WorkflowStorage,
    FINAL_STATUS_STRINGS, KEY_DELIMITER,
};
use crate::types::*;
use async_trait::async_trait;
use aws_sdk_dynamodb::{
    client::Waiters,
    error::ProvideErrorMetadata,
    operation::{
        create_table::builders::CreateTableFluentBuilder, delete_item::DeleteItemError,
        query::builders::QueryFluentBuilder,
        transact_write_items::TransactWriteItemsError,
        update_item::{builders::UpdateItemFluentBuilder, UpdateItemError},
    },
    types::{
        AttributeDefinition, AttributeValue, BillingMode, ConditionCheck, GlobalSecondaryIndex,
        GlobalSecondaryIndexDescription, KeySchemaElement, KeyType, Projection, ProjectionType,
        Put, ReturnValue, ScalarAttributeType, TableDescription, TransactWriteItem,
    },
    Client as DynamoDbClient,
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use chrono::Utc;
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_common::paging::{encode_token, overfetch_limit, Page, MAX_PAGE_SIZE};
use plexspaces_common::stable_bucket;
use prost::Message as ProstMessage;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinSet;
use tracing::{debug, error, instrument, warn};


/// DynamoDB implementation of [`WorkflowStorage`].
///
/// The storage contract and its semantics are documented on the trait; the module
/// documentation above describes the table layout this implementation keeps.
#[derive(Clone)]
pub struct DynamoDBWorkflowStorage {
    /// DynamoDB client
    client: DynamoDbClient,
    /// Table name prefix (e.g., "plexspaces-workflow")
    table_prefix: String,
    /// Schema version
    schema_version: u32,
    /// Execution, step and signal ids; strictly increasing within this instance, so that items
    /// ordered by id after a one-second timestamp tie come back in creation order (see
    /// [`MonotonicIds`]).
    ids: Arc<MonotonicIds>,
    /// Rung by `send_signal` for the steps waiting on a signal (see `signal_bell`).
    signal_bell: Arc<tokio::sync::Notify>,
}

impl DynamoDBWorkflowStorage {
    /// Create a new DynamoDB WorkflowStorage.
    ///
    /// ## Arguments
    /// * `region` - AWS region (e.g., "us-east-1")
    /// * `table_prefix` - Table name prefix (tables will be: {prefix}-definitions, {prefix}-executions, etc.)
    /// * `endpoint_url` - Optional endpoint URL (for DynamoDB Local testing)
    #[instrument(skip(region, table_prefix, endpoint_url), fields(region = %region, table_prefix = %table_prefix))]
    pub async fn new(
        region: String,
        table_prefix: String,
        endpoint_url: Option<String>,
    ) -> Result<Self, WorkflowError> {
        let start_time = std::time::Instant::now();

        // Build AWS config
        let mut config_builder = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new(region.clone()));

        if let Some(endpoint) = endpoint_url {
            config_builder = config_builder.endpoint_url(endpoint);
        }

        let config = config_builder.load().await;
        let client = DynamoDbClient::new(&config);

        // Create tables if they don't exist
        Self::ensure_definitions_table_exists(&client, &format!("{}-definitions", table_prefix))
            .await?;
        Self::ensure_executions_table_exists(&client, &format!("{}-executions", table_prefix))
            .await?;
        Self::ensure_step_executions_table_exists(
            &client,
            &format!("{}-step-executions", table_prefix),
        )
        .await?;
        Self::ensure_signals_table_exists(&client, &format!("{}-signals", table_prefix)).await?;

        let duration = start_time.elapsed();
        metrics::histogram!(
            "plexspaces_workflow_ddb_init_duration_seconds",
            "backend" => "dynamodb"
        )
        .record(duration.as_secs_f64());

        if tracing::enabled!(tracing::Level::DEBUG) {
            debug!(
                table_prefix = %table_prefix,
                region = %region,
                duration_ms = duration.as_millis(),
                "DynamoDB WorkflowStorage initialized"
            );
        }

        Ok(Self {
            client,
            table_prefix,
            schema_version: 1,
            ids: Arc::new(MonotonicIds::new()),
            signal_bell: Arc::new(tokio::sync::Notify::new()),
        })
    }

}

use support::*;
pub use support::RECOVERY_SHARDS;
mod recovery;
mod items;
mod schema;
mod storage_impl;
mod support;
mod writes;

#[cfg(test)]
mod tests;
