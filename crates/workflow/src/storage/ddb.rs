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
//! ```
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
//! ```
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
//! ```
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
//! ```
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
    scoped_fields, PageRequest, MAX_STALE_CURSORS, MAX_STALE_TOKEN_LEN, STALE_CURSOR_FIELDS,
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

/// A DynamoDB item.
type Item = HashMap<String, AttributeValue>;

/// Separates the execution id from the ULID in a step execution id.
const STEP_ID_SEPARATOR: char = ':';

/// Prefix of the sort key of a definition version.
const DEFINITION_SORT_PREFIX: &str = "DEF#";

/// Prefix of the sort key of a step execution.
const STEP_SORT_PREFIX: &str = "STEP#";

/// Sort key of an execution item.
const EXECUTION_SORT_KEY: &str = "EXEC";

/// Executions of a node that `release_ownership` reads, and then releases, per page. Decision:
/// 100, so a node that owns thousands of executions at shutdown reads them in bounded pages
/// instead of holding the whole list; the writes stay sequential.
const RELEASE_PAGE_SIZE: usize = 100;

/// Most DynamoDB requests ONE [`query_items`] call makes while it fills a page past a filter.
///
/// Decision: a filtered query (name prefix, statuses of a node, definition
/// id, the scope of a stale scan) is repeated from its `LastEvaluatedKey` until enough items
/// matched, but never more than this many times per call; then the partial result is returned
/// WITH the resume key (the page is short and has a cursor, the paging contract's short-page
/// rule), so one call never scans a whole partition. Each request evaluates at most the items
/// still missing, so a call evaluates at most `MAX_QUERY_ROUNDS * want` items (about 10,000
/// for the largest page). Rejected: no cap (one call over a million filtered items) and a
/// cap on matches only (does not bound the work when nothing matches).
const MAX_QUERY_ROUNDS: usize = 10;

/// The position of an entry of the recovery index in the merged stale order: (last heartbeat,
/// tenant, namespace, execution id). Derived `Ord` is the order of the SQL stale scan.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct StaleKey {
    heartbeat: i64,
    tenant: String,
    namespace: String,
    execution_id: String,
}

impl StaleKey {
    /// The position of a recovery index entry (or of a `LastEvaluatedKey` of the index):
    /// `last_heartbeat` and the table key `{tenant}#{namespace}#{execution id}`. `None` if the
    /// item has neither.
    fn from_item(item: &Item) -> Option<Self> {
        let heartbeat = DynamoDBWorkflowStorage::number_attr::<i64>(item, "last_heartbeat").ok()??;
        let pk = DynamoDBWorkflowStorage::string_attr(item, "pk");
        let mut parts = pk.splitn(3, KEY_DELIMITER);
        Some(Self {
            heartbeat,
            tenant: parts.next()?.to_string(),
            namespace: parts.next()?.to_string(),
            execution_id: parts.next()?.to_string(),
        })
    }

    /// The table key of the execution.
    fn pk(&self) -> String {
        format!("{}{KEY_DELIMITER}{}{KEY_DELIMITER}{}", self.tenant, self.namespace, self.execution_id)
    }
}

/// Where one shard query of a stale scan continues: after `after` (the key of the last entry of
/// that shard that was returned), or from the start of the shard.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StaleCursor {
    /// The recovery index partition, `{status}#{shard}`.
    shard: String,
    after: Option<StaleKey>,
}

/// The sort key of an execution in the status and node indexes: its creation time, padded to a
/// fixed width so that byte order is numeric order, then its id. IMMUTABLE for the life of the
/// item, which is what makes a sweep over those indexes stable.
fn created_key(created_at: i64, execution_id: &str) -> String {
    format!("{created_at:020}#{execution_id}")
}

/// The `[creation time, execution id]` of a `created_key`, in the form tokens carry them;
/// `None` for a key that is not one.
fn created_key_parts(key: &str) -> Option<(i64, &str)> {
    let (created_at, execution_id) = key.split_once('#')?;
    Some((created_at.parse::<i64>().ok().filter(|time| *time >= 0)?, execution_id))
}

/// Definitions of one scope, keyed by `tenant_namespace` and `pk`.
const SCOPE_INDEX: &str = "scope_index";

/// Executions of one scope by status.
const STATUS_INDEX: &str = "status_index";

/// Executions of one scope by owning node.
const NODE_INDEX: &str = "node_index";

/// In-flight executions of every tenant by status shard, ordered by last heartbeat.
const RECOVERY_INDEX: &str = "recovery_index";

/// Executions of one version of a definition.
const DEFINITION_INDEX: &str = "definition_index";

/// Partitions per status of the recovery index. The in-flight executions of one status spread
/// over this many index partitions, so that a busy cluster does not write them all to one.
pub const RECOVERY_SHARDS: u64 = 8;

/// Statuses the recovery index holds: PENDING and RUNNING (see `is_in_flight`).
const RECOVERY_STATUSES: u64 = 2;

// A stale token holds one cursor per shard query, that is one per shard of each in-flight status;
// the token bound (`MAX_STALE_TOKEN_LEN`) is sized from `MAX_STALE_CURSORS`, so changing the
// shard count or the in-flight statuses without resizing it must not compile
const _: () = assert!(MAX_STALE_CURSORS as u64 == RECOVERY_SHARDS * RECOVERY_STATUSES);

/// Queries of the recovery index that run at once during a stale scan.
const RECOVERY_QUERY_CONCURRENCY: usize = 4;

/// Reads of recovery candidates from the table that run at once during a stale scan.
const CANDIDATE_READ_CONCURRENCY: usize = 16;

/// How long table creation may take before the storage gives up.
const TABLE_ACTIVE_TIMEOUT: Duration = Duration::from_secs(60);

/// What a takeover of a stale execution changes: the owner, its heartbeat, the counted attempt
/// and the time before which the execution is not claimed again.
const CLAIM_UPDATE: &str = "SET node_id = :node_id, version = version + :one, \
     last_heartbeat = :now, updated_at = :now, node_owner = :node_owner, \
     resume_attempts = :next_attempts, not_before = :not_before";

/// What a takeover (or an exhaustion) requires: an execution in flight whose last heartbeat, or
/// without one the last update, predates the cutoff; not backed off; with the attempt count the
/// caller read. Checked on the base table, whatever an index said.
const CLAIM_CONDITION: &str = "attribute_exists(pk) AND #status IN (:running, :pending) AND \
     (last_heartbeat < :cutoff OR \
     (attribute_not_exists(last_heartbeat) AND updated_at < :cutoff)) AND \
     (attribute_not_exists(not_before) OR not_before <= :now) AND resume_attempts = :expected";

/// What a heartbeat after the backoff does: the counter and the backoff are reset. Its condition
/// holds only for the owner, with a backoff that has passed.
const BACKOFF_RESET_UPDATE: &str = "SET resume_attempts = :zero REMOVE not_before";
const BACKOFF_RESET_CONDITION: &str =
    "node_id = :node_id AND attribute_exists(not_before) AND not_before <= :now";

/// A global secondary index of a table: its keys and what it projects.
struct IndexSpec {
    name: &'static str,
    partition_key: &'static str,
    sort_key: &'static str,
    projection: ProjectionType,
    /// The non-key attributes an `Include` projection carries (empty for the other kinds).
    included: &'static [&'static str],
}

/// Definitions of one scope, ordered by `definition_order` (`{id}#{version}`), which is unique
/// per version so that the order of the versions of one id does not depend on how DynamoDB
/// orders index entries with equal keys. Projects everything: a listing reads the definitions
/// from it.
const SCOPE_INDEX_SPEC: IndexSpec = IndexSpec {
    name: SCOPE_INDEX,
    partition_key: "tenant_namespace",
    sort_key: "definition_order",
    projection: ProjectionType::All,
    included: &[],
};

/// Executions of one scope in one status (`status_scope` =
/// `{tenant}#{namespace}#{STATUS}`, rewritten by every status write), ordered by the immutable
/// `created_key`. Projects everything: a listing reads the executions from it.
const STATUS_INDEX_SPEC: IndexSpec = IndexSpec {
    name: STATUS_INDEX,
    partition_key: "status_scope",
    sort_key: "created_key",
    projection: ProjectionType::All,
    included: &[],
};

/// Executions of one node (`node_owner` = `{tenant}#{namespace}#{node_id}`, set by creation
/// with an owner and by a takeover, removed by a release; sparse), ordered by the immutable
/// `created_key`. Projects everything.
const NODE_INDEX_SPEC: IndexSpec = IndexSpec {
    name: NODE_INDEX,
    partition_key: "node_owner",
    sort_key: "created_key",
    projection: ProjectionType::All,
    included: &[],
};

/// In-flight executions by status shard. Projects the keys and `not_before`: a candidate is read
/// from the table, but the backoff filter of the stale scan runs on the index query, before the
/// read, so a pile of backed-off executions costs no table reads. Decision: INCLUDE
/// `not_before`, not ALL (the index would copy every execution's input and output) and not keys
/// only (a backed-off row would be read from the table on every scan just to be dropped).
const RECOVERY_INDEX_SPEC: IndexSpec = IndexSpec {
    name: RECOVERY_INDEX,
    partition_key: "recovery_shard",
    sort_key: "last_heartbeat",
    projection: ProjectionType::Include,
    included: &["not_before"],
};

/// Executions by the definition version they run, to refuse deleting a referenced definition.
/// Keys only: the lookup asks whether an execution exists, never for its contents. Not sparse:
/// the attribute is written at creation and never changed, so every execution is indexed for
/// as long as its item exists.
const DEFINITION_INDEX_SPEC: IndexSpec = IndexSpec {
    name: DEFINITION_INDEX,
    partition_key: "definition_ref",
    sort_key: "pk",
    projection: ProjectionType::KeysOnly,
    included: &[],
};

/// Latency and outcome metrics of one storage operation, recorded as
/// `plexspaces_workflow_ddb_{operation}_duration_seconds`, `..._total` (labelled with the
/// result) and `..._errors_total`.
struct Operation {
    name: &'static str,
    started: std::time::Instant,
}

impl Operation {
    /// Starts timing the operation `name`.
    fn start(name: &'static str) -> Self {
        Self {
            name,
            started: std::time::Instant::now(),
        }
    }

    /// Records the duration and counts the call under `result`.
    fn finish(self, result: &'static str) {
        metrics::histogram!(
            format!("plexspaces_workflow_ddb_{}_duration_seconds", self.name),
            "backend" => "dynamodb"
        )
        .record(self.started.elapsed().as_secs_f64());
        metrics::counter!(
            format!("plexspaces_workflow_ddb_{}_total", self.name),
            "backend" => "dynamodb",
            "result" => result
        )
        .increment(1);
    }

    /// Counts a failed call.
    fn failed(self) {
        metrics::counter!(
            format!("plexspaces_workflow_ddb_{}_errors_total", self.name),
            "backend" => "dynamodb"
        )
        .increment(1);
    }
}

/// Runs `jobs` with at most `limit` in flight and returns their results in completion order.
/// The first failure is returned and the jobs still running are aborted.
async fn run_bounded<T, F>(jobs: Vec<F>, limit: usize) -> Result<Vec<T>, WorkflowError>
where
    F: Future<Output = Result<T, WorkflowError>> + Send + 'static,
    T: Send + 'static,
{
    let mut waiting = jobs.into_iter();
    let mut running = JoinSet::new();
    let mut results = Vec::new();
    loop {
        while running.len() < limit.max(1) {
            match waiting.next() {
                Some(job) => {
                    running.spawn(job);
                }
                None => break,
            }
        }
        let Some(joined) = running.join_next().await else {
            return Ok(results);
        };
        let outcome = joined
            .map_err(|e| WorkflowError::Storage(format!("DynamoDB task failed: {}", e)))?;
        results.push(outcome?);
    }
}

/// A DynamoDB Query that is read a bounded number of items at a time (see [`query_items`]).
#[derive(Clone)]
struct QuerySpec {
    table: String,
    index: Option<&'static str>,
    consistent: bool,
    key_condition: String,
    filter: Option<String>,
    projection: Option<&'static str>,
    names: Vec<(&'static str, &'static str)>,
    values: Vec<(String, AttributeValue)>,
    /// Client-side condition: keep only items whose `pk` starts with this. Used where the
    /// condition cannot be a `FilterExpression` (it names an attribute that is a key of the
    /// table but not of the queried index).
    pk_prefix: Option<String>,
}

impl QuerySpec {
    fn new(table: String, key_condition: impl Into<String>) -> Self {
        Self {
            table,
            index: None,
            consistent: false,
            key_condition: key_condition.into(),
            filter: None,
            projection: None,
            names: Vec::new(),
            values: Vec::new(),
            pk_prefix: None,
        }
    }

    fn index(mut self, index: &'static str) -> Self {
        self.index = Some(index);
        self
    }

    fn consistent(mut self) -> Self {
        self.consistent = true;
        self
    }

    fn filter(mut self, expression: String) -> Self {
        self.filter = Some(expression);
        self
    }

    fn project(mut self, expression: &'static str) -> Self {
        self.projection = Some(expression);
        self
    }

    fn name(mut self, placeholder: &'static str, attribute: &'static str) -> Self {
        self.names.push((placeholder, attribute));
        self
    }

    fn value(mut self, placeholder: impl Into<String>, value: AttributeValue) -> Self {
        self.values.push((placeholder.into(), value));
        self
    }

    fn pk_prefix(mut self, prefix: Option<String>) -> Self {
        self.pk_prefix = prefix;
        self
    }

    /// One `Query` request of this spec, evaluating at most `limit` items after `start`.
    fn request(&self, client: &DynamoDbClient, limit: usize, start: Option<Item>) -> QueryFluentBuilder {
        let mut query = client
            .query()
            .table_name(&self.table)
            .key_condition_expression(&self.key_condition)
            .limit(i32::try_from(limit).unwrap_or(i32::MAX));
        if let Some(index) = self.index {
            query = query.index_name(index);
        }
        if self.consistent {
            query = query.consistent_read(true);
        }
        if let Some(filter) = &self.filter {
            query = query.filter_expression(filter);
        }
        if let Some(projection) = self.projection {
            query = query.projection_expression(projection);
        }
        for (placeholder, attribute) in &self.names {
            query = query.expression_attribute_names(*placeholder, *attribute);
        }
        for (placeholder, value) in &self.values {
            query = query.expression_attribute_values(placeholder, value.clone());
        }
        query.set_exclusive_start_key(start)
    }
}

/// What [`query_items`] read.
struct Read {
    /// The matching items, in key order, at most the `want` asked for.
    items: Vec<Item>,
    /// `None`: the query ended, there is nothing after `items`. `Some(key)`: more may follow,
    /// and `key` is the `LastEvaluatedKey` DynamoDB returned with the last request: everything
    /// before it was evaluated (it can lie beyond the last item when a filter removed items).
    resume: Option<Item>,
}

/// Reads up to `want` items that match `spec`, in key order, strictly after `start`.
///
/// DynamoDB's `Limit` counts the items a Query EVALUATES, before a `FilterExpression` removes
/// some, and a response can end early at 1 MB, so one request may return fewer than `want`
/// items while more exist. The query is therefore repeated from its `LastEvaluatedKey` until
/// `want` items matched or the partition ended, but at most
/// [`MAX_QUERY_ROUNDS`] times: when the cap is hit the partial
/// result is returned with `resume` set, so a short page always carries its cursor. Each request
/// asks for no more items than are still missing, so at most `want` items are read when nothing
/// is filtered.
async fn query_items(
    client: DynamoDbClient,
    spec: QuerySpec,
    mut start: Option<Item>,
    want: usize,
) -> Result<Read, WorkflowError> {
    let mut items: Vec<Item> = Vec::new();
    let mut resume = None;
    for _ in 0..MAX_QUERY_ROUNDS {
        if items.len() >= want {
            break;
        }
        let query = spec.request(&client, want - items.len(), start.take());
        let result = query.send().await.map_err(|e| {
            error!(error = %e, table = %spec.table, "DynamoDB page query failed");
            WorkflowError::Storage(format!("DynamoDB query failed: {}", e))
        })?;
        items.extend(
            result
                .items()
                .iter()
                .filter(|item| {
                    spec.pk_prefix.as_deref().map_or(true, |prefix| {
                        DynamoDBWorkflowStorage::string_attr(item, "pk").starts_with(prefix)
                    })
                })
                .cloned(),
        );
        resume = result.last_evaluated_key().cloned();
        match &resume {
            Some(key) => start = Some(key.clone()),
            None => break,
        }
    }
    Ok(Read { items, resume })
}

/// The cursors a stale scan continues with after a merged page: for each shard that is not
/// finished, the key of the last entry the page took from it; a shard the page took nothing from
/// keeps its cursor, or, if it was cut short with nothing to give, moves to the position its read
/// reached (always a key DynamoDB returned).
fn next_stale_cursors(cursors: &[StaleCursor], streams: &[StreamOutcome<StaleKey>]) -> Vec<StaleCursor> {
    cursors
        .iter()
        .zip(streams)
        .filter_map(|(cursor, outcome)| {
            let after = match (&outcome.last_emitted, outcome.left > 0, &outcome.horizon) {
                (Some(last), true, _) | (Some(last), false, Some(_)) => Some(last.clone()),
                (None, true, _) => cursor.after.clone(),
                (None, false, Some(horizon)) => Some(horizon.clone()),
                // Nothing left in this shard: it is finished
                (Some(_), false, None) | (None, false, None) => return None,
            };
            Some(StaleCursor { shard: cursor.shard.clone(), after })
        })
        .collect()
}

/// A [`Read`] of an execution index partition as a stream for [`merge`], keyed by `created_key`;
/// its horizon is the `created_key` of the `LastEvaluatedKey`.
fn execution_stream(read: Read) -> Stream<String, Item> {
    let key = |item: &Item| DynamoDBWorkflowStorage::string_attr(item, "created_key").to_string();
    Stream {
        horizon: read.resume.as_ref().map(key),
        items: read.items.into_iter().map(|item| (key(&item), item)).collect(),
    }
}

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
        })
    }

    /// Name of the definitions table.
    fn definitions_table(&self) -> String {
        format!("{}-definitions", self.table_prefix)
    }

    /// Name of the executions table.
    fn executions_table(&self) -> String {
        format!("{}-executions", self.table_prefix)
    }

    /// Name of the step executions table.
    fn step_executions_table(&self) -> String {
        format!("{}-step-executions", self.table_prefix)
    }

    /// Name of the signals table.
    fn signals_table(&self) -> String {
        format!("{}-signals", self.table_prefix)
    }

    /// Create composite partition key for tenant isolation. The scope check
    /// ([`require_scope`]) refuses an empty tenant or namespace and one with the key
    /// delimiter, which is what keeps `{tenant}#{namespace}#` identifying exactly one scope;
    /// every key is built through it. The same rule applies to the SQL backend.
    fn composite_key(ctx: &RequestContext, entity_id: &str) -> Result<String, WorkflowError> {
        let (tenant_id, namespace) = require_scope(ctx)?;
        Ok(format!("{tenant_id}#{namespace}#{entity_id}"))
    }

    /// Create tenant_namespace key for GSI.
    fn tenant_namespace_key(ctx: &RequestContext) -> Result<String, WorkflowError> {
        let (tenant_id, namespace) = require_scope(ctx)?;
        Ok(format!("{tenant_id}#{namespace}"))
    }

    /// Partition key of a definition: all its versions live in this partition.
    fn definition_partition(ctx: &RequestContext, id: &str) -> Result<String, WorkflowError> {
        require_scope(ctx)?;
        Self::composite_key(ctx, require_definition_part("id", id)?)
    }

    /// Partition of the `definition_index` for one version of a definition:
    /// `{tenant}#{namespace}#{id}#{version}`. Tenant, namespace, id and version are free of
    /// the key delimiter, so the key identifies exactly one version in exactly one scope and
    /// no other tenant's executions can match it.
    fn definition_reference_key(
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
    fn definition_sort_key(version: &str) -> Result<String, WorkflowError> {
        let version = require_definition_part("version", version)?;
        Ok(format!("{DEFINITION_SORT_PREFIX}{version}"))
    }

    /// `(partition key, sort key)` of one version of a definition.
    fn definition_key(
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
    fn condition_failed(
        error: &aws_sdk_dynamodb::error::SdkError<UpdateItemError>,
    ) -> bool {
        error
            .as_service_error()
            .is_some_and(UpdateItemError::is_conditional_check_failed_exception)
    }

    /// Whether a `delete_item` failed because its condition expression was not met.
    fn delete_condition_failed(
        error: &aws_sdk_dynamodb::error::SdkError<DeleteItemError>,
    ) -> bool {
        error
            .as_service_error()
            .is_some_and(DeleteItemError::is_conditional_check_failed_exception)
    }

    /// Whether a transaction was cancelled because its first item, the existence check of the
    /// parent item, failed its condition.
    fn first_check_failed(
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
    async fn ensure_table_exists(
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
                return Err(WorkflowError::Storage(format!(
                    "Failed to create DynamoDB table: {}",
                    e
                )));
            }
        }
        Self::wait_for_table_active(client, table_name).await
    }

    /// The request that creates `table_name` with its indexes.
    fn create_table_request(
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
    fn global_index(spec: &IndexSpec) -> Result<GlobalSecondaryIndex, WorkflowError> {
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
    fn check_indexes(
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
            if keys != [(spec.partition_key, &KeyType::Hash), (spec.sort_key, &KeyType::Range)]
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
    async fn describe_table(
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
        Err(WorkflowError::Storage(format!(
            "Failed to check table existence: {} (code: {})",
            error_message, error_code
        )))
    }

    /// A key schema element for `attribute_name`.
    fn key_schema(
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
    fn attribute(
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
    async fn ensure_definitions_table_exists(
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
    async fn ensure_executions_table_exists(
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
    async fn ensure_step_executions_table_exists(
        client: &DynamoDbClient,
        table_name: &str,
    ) -> Result<(), WorkflowError> {
        Self::ensure_table_exists(client, table_name, &[], &[]).await
    }

    /// Ensure the signals table exists.
    async fn ensure_signals_table_exists(
        client: &DynamoDbClient,
        table_name: &str,
    ) -> Result<(), WorkflowError> {
        Self::ensure_table_exists(client, table_name, &[], &[]).await
    }

    /// Waits until `table_name` is ACTIVE (it may still be CREATING, started by this node or
    /// another one).
    async fn wait_for_table_active(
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
                WorkflowError::Storage(format!(
                    "Table {} did not become active: {}",
                    table_name, e
                ))
            })
    }

    /// Helper: Read a stored JSON text attribute as a protobuf `Value`; an absent attribute
    /// is `None`
    fn json_attr_to_value(item: &Item, key: &str) -> Result<Option<prost_types::Value>, WorkflowError> {
        let Some(attribute) = item.get(key) else {
            return Ok(None);
        };
        let text = attribute
            .as_s()
            .map_err(|_| WorkflowError::Serialization(format!("Invalid {}", key)))?;
        let value = serde_json::from_str::<Value>(text)
            .map_err(|e| WorkflowError::Serialization(format!("Invalid {}: {}", key, e)))?;
        json_value_to_prost_value(&value).map(Some)
    }

    /// Helper: the sort-key prefix shared by all signals named `signal_name`. The name is
    /// escaped so that a name containing the key delimiter cannot match another name's prefix.
    fn signal_sk_prefix(signal_name: &str) -> String {
        let escaped = signal_name.replace('%', "%25").replace(KEY_DELIMITER, "%23");
        format!("SIGNAL#{escaped}#")
    }

    /// Helper: the execution id embedded in a step execution id (`{execution_id}:{ulid}`)
    fn execution_id_of_step(step_exec_id: &str) -> Option<&str> {
        step_exec_id
            .rsplit_once(STEP_ID_SEPARATOR)
            .map(|(execution_id, _)| execution_id)
            .filter(|execution_id| !execution_id.is_empty())
    }

    /// Helper: the string attribute `key` of an item, or "" (for log fields)
    fn string_attr<'a>(item: &'a Item, key: &str) -> &'a str {
        item.get(key)
            .and_then(|v| v.as_s().ok())
            .map_or("", String::as_str)
    }

    /// Helper: the string attribute `key`, or "" if the item has none; an attribute of
    /// another type is an error rather than a silent default
    fn optional_string_attr(item: &Item, key: &str) -> Result<String, WorkflowError> {
        match item.get(key) {
            None => Ok(String::new()),
            Some(value) => value
                .as_s()
                .cloned()
                .map_err(|_| WorkflowError::Serialization(format!("Invalid {}", key))),
        }
    }

    /// Helper: the number attribute `key`, or `None` if the item has none; an attribute of
    /// another type or one that does not parse is an error rather than a silent default
    fn number_attr<T: std::str::FromStr>(
        item: &Item,
        key: &str,
    ) -> Result<Option<T>, WorkflowError> {
        let Some(value) = item.get(key) else {
            return Ok(None);
        };
        value
            .as_n()
            .ok()
            .and_then(|number| number.parse().ok())
            .map(Some)
            .ok_or_else(|| WorkflowError::Serialization(format!("Invalid {}", key)))
    }

    /// Helper: the labels map of an execution item; absent means no labels, and anything but
    /// a map of strings is an error
    fn labels_attr(item: &Item) -> Result<HashMap<String, String>, WorkflowError> {
        let invalid = || WorkflowError::Serialization("Invalid labels".to_string());
        let Some(labels) = item.get("labels") else {
            return Ok(HashMap::new());
        };
        labels
            .as_m()
            .map_err(|_| invalid())?
            .iter()
            .map(|(key, value)| Ok((key.clone(), value.as_s().map_err(|_| invalid())?.clone())))
            .collect()
    }

    /// Reads the item at `(pk, sk)` of `table` with a strongly consistent read, so that a
    /// missing item really is missing and a write is visible to the next read.
    async fn get_item(
        &self,
        table: String,
        pk: String,
        sk: &str,
    ) -> Result<Option<Item>, WorkflowError> {
        self.client
            .get_item()
            .table_name(&table)
            .consistent_read(true)
            .key("pk", AttributeValue::S(pk))
            .key("sk", AttributeValue::S(sk.to_string()))
            .send()
            .await
            .map(|result| result.item().cloned())
            .map_err(|e| {
                error!(error = %e, table = %table, "DynamoDB get_item failed");
                WorkflowError::Storage(format!("DynamoDB get_item failed: {}", e))
            })
    }

    /// Helper: up to `want` definition items of the caller's scope strictly after the
    /// `definition_order` value `after`, in the order of the eventually consistent scope index,
    /// optionally only those whose name starts with `name_prefix` (a `FilterExpression`, repeated
    /// by [`query_items`] until `want` matched, the scope ended or the round cap was hit).
    ///
    /// The index sort key `definition_order` is `{id}#{version}`, unique per version and
    /// immutable, so the order is (id, version) in byte order, the SQL order: a definition id
    /// holds no byte below `#` (`require_definition_part`), so the delimiter sorts below every
    /// byte of an id and there is no exception. The continuation is a RANGE condition
    /// on the sort key, not an `ExclusiveStartKey`, so a definition deleted between two pages
    /// cannot invalidate the cursor.
    async fn definition_items(
        &self,
        ctx: &RequestContext,
        name_prefix: Option<&str>,
        after: Option<String>,
        want: usize,
    ) -> Result<Read, WorkflowError> {
        let key_condition = match after {
            Some(_) => "tenant_namespace = :tn AND definition_order > :after",
            None => "tenant_namespace = :tn",
        };
        let mut spec = QuerySpec::new(self.definitions_table(), key_condition)
            .index(SCOPE_INDEX)
            .value(":tn", AttributeValue::S(Self::tenant_namespace_key(ctx)?));
        if let Some(after) = after {
            spec = spec.value(":after", AttributeValue::S(after));
        }
        // An empty prefix matches every name, as on SQL
        if let Some(prefix) = name_prefix.filter(|prefix| !prefix.is_empty()) {
            spec = spec
                .filter("begins_with(#name, :prefix)".to_string())
                .name("#name", "name")
                .value(":prefix", AttributeValue::S(prefix.to_string()));
        }
        query_items(self.client.clone(), spec, None, want).await
    }

    /// The `definition_order` value of version `version` of definition `id`.
    fn definition_order(id: &str, version: &str) -> String {
        format!("{id}{KEY_DELIMITER}{version}")
    }

    /// Helper: the `definition_order` a definition listing continues after, from the token
    /// fields `[definition id, version]` (already scope-checked). A pair that could not be a
    /// stored definition is a malformed token.
    fn definition_token_position(after: &[String]) -> Result<String, WorkflowError> {
        require_definition_part("id", &after[0]).map_err(|_| malformed_token())?;
        require_definition_part("version", &after[1]).map_err(|_| malformed_token())?;
        Ok(Self::definition_order(&after[0], &after[1]))
    }

    /// Helper: whether any execution of the caller's scope runs version `version` of
    /// definition `id`, from the eventually consistent `definition_index`: an execution created
    /// a moment ago may not be seen yet, so the answer is "no execution was indexed", not a
    /// guarantee.
    async fn definition_is_referenced(
        &self,
        ctx: &RequestContext,
        id: &str,
        version: &str,
    ) -> Result<bool, WorkflowError> {
        let reference = Self::definition_reference_key(ctx, id, version)?;
        let result = self
            .client
            .query()
            .table_name(self.executions_table())
            .index_name(DEFINITION_INDEX)
            .key_condition_expression("definition_ref = :reference")
            .expression_attribute_values(":reference", AttributeValue::S(reference))
            .limit(1)
            .send()
            .await
            .map_err(|e| {
                error!(error = %e, definition_id = %id, "Failed to query executions of a definition");
                WorkflowError::Storage(format!("DynamoDB query failed: {}", e))
            })?;
        Ok(!result.items().is_empty())
    }

    /// Helper: every version of definition `id`, read [`MAX_PAGE_SIZE`] at a time. Used where
    /// all of one definition's versions are needed before any is touched (deleting every
    /// version refuses first if any is referenced); the number of versions of ONE definition is
    /// the bound.
    async fn all_definition_versions(
        &self,
        ctx: &RequestContext,
        id: &str,
    ) -> Result<Vec<String>, WorkflowError> {
        let mut versions = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let read = self
                .definition_sort_keys(ctx, id, after.as_deref(), MAX_PAGE_SIZE)
                .await?;
            versions.extend(
                read.items
                    .iter()
                    .map(|item| Self::string_attr(item, "sk"))
                    .filter_map(|sort_key| sort_key.strip_prefix(DEFINITION_SORT_PREFIX))
                    .map(str::to_string),
            );
            // No filter here, so a read that is not the end is full and has a last item
            match (read.resume, read.items.last()) {
                (Some(_), Some(last)) => after = Some(Self::string_attr(last, "sk").to_string()),
                _ => return Ok(versions),
            }
        }
    }

    /// Helper: up to `want` sort-key items (`DEF#{version}`, in byte order) of the versions of
    /// definition `id` strictly after the sort key `after`, from a strongly consistent query on
    /// the definition's partition. The continuation is a range condition on the sort key (the
    /// partition holds only `DEF#` items), not an `ExclusiveStartKey`, so a version deleted
    /// between two pages cannot invalidate the cursor.
    async fn definition_sort_keys(
        &self,
        ctx: &RequestContext,
        id: &str,
        after: Option<&str>,
        want: usize,
    ) -> Result<Read, WorkflowError> {
        let pk = Self::definition_partition(ctx, id)?;
        let key_condition = match after {
            Some(_) => "pk = :pk AND sk > :after",
            None => "pk = :pk AND begins_with(sk, :prefix)",
        };
        let mut spec = QuerySpec::new(self.definitions_table(), key_condition)
            .consistent()
            .project("#sk")
            .name("#sk", "sk")
            .value(":pk", AttributeValue::S(pk));
        spec = match after {
            Some(sort_key) => spec.value(":after", AttributeValue::S(sort_key.to_string())),
            None => spec.value(":prefix", AttributeValue::S(DEFINITION_SORT_PREFIX.to_string())),
        };
        query_items(self.client.clone(), spec, None, want).await
    }

    /// Helper: removes and returns the oldest signal named `signal_name` as
    /// `(signal_id, payload)`.
    ///
    /// The oldest key is read with a strongly consistent query and deleted with
    /// `attribute_exists`, returning the old item: of several consumers exactly one deletes a
    /// given signal and receives its payload, the others retry with the next signal. A failed
    /// delete returns no payload.
    async fn take_oldest_signal(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        signal_name: &str,
    ) -> Result<Option<(String, String)>, WorkflowError> {
        let table_name = self.signals_table();
        let pk = Self::composite_key(ctx, execution_id)?;

        loop {
            let found = self
                .client
                .query()
                .table_name(&table_name)
                .consistent_read(true)
                .key_condition_expression("pk = :pk AND begins_with(sk, :sk_prefix)")
                .expression_attribute_values(":pk", AttributeValue::S(pk.clone()))
                .expression_attribute_values(
                    ":sk_prefix",
                    AttributeValue::S(Self::signal_sk_prefix(signal_name)),
                )
                .limit(1)
                .scan_index_forward(true)
                .send()
                .await
                .map_err(|e| {
                    error!(error = %e, execution_id = %execution_id, "Failed to check signal");
                    WorkflowError::Storage(format!("DynamoDB query failed: {}", e))
                })?;
            let Some(item) = found.items().first() else {
                return Ok(None);
            };

            match self.delete_signal(&table_name, &pk, item).await {
                Ok(taken) => return Ok(Some(taken)),
                // Another consumer took this signal first
                Err(e) if Self::delete_condition_failed(&e) => continue,
                Err(e) => {
                    error!(error = %e, execution_id = %execution_id, "Failed to consume signal");
                    return Err(WorkflowError::Storage(format!(
                        "DynamoDB delete_item failed: {}",
                        e
                    )));
                }
            }
        }
    }

    /// Deletes the signal `item` of partition `pk` if it still exists and returns
    /// `(signal_id, payload)` of the deleted item.
    async fn delete_signal(
        &self,
        table_name: &str,
        pk: &str,
        item: &Item,
    ) -> Result<(String, String), aws_sdk_dynamodb::error::SdkError<DeleteItemError>> {
        let deleted = self
            .client
            .delete_item()
            .table_name(table_name)
            .key("pk", AttributeValue::S(pk.to_string()))
            .key("sk", AttributeValue::S(Self::string_attr(item, "sk").to_string()))
            .condition_expression("attribute_exists(pk)")
            .return_values(ReturnValue::AllOld)
            .send()
            .await?;
        // The condition guarantees the old item is returned
        let removed = deleted.attributes().cloned().unwrap_or_default();
        Ok((
            Self::string_attr(&removed, "signal_id").to_string(),
            Self::string_attr(&removed, "payload").to_string(),
        ))
    }

    /// Helper: a stale-scan item as `(last seen, scope of its own, execution)`; an item without
    /// a complete scope cannot be recovered and is an error. The last-seen time is the
    /// heartbeat or, for an item without one, its last update (like the SQL backend and the
    /// condition of `claim_stale_execution`). Every item this storage writes has a heartbeat
    /// from creation, so the fallback matters only for an item written by something else; such
    /// an item is not in the sparse `recovery_index` (its sort key is the heartbeat), so the
    /// scan does not nominate it, while a claim by id still treats it as stale by `updated_at`.
    fn stale_entry(item: &Item) -> Result<(i64, RequestContext, WorkflowExecution), WorkflowError> {
        // tenant-source: the stored row's own tenant and namespace (`require_scope` rejects a
        // row without a complete scope).
        let scope = RequestContext::new_without_auth(
            Self::string_attr(item, "tenant_id").to_string(),
            Self::string_attr(item, "namespace").to_string(),
        );
        require_scope(&scope).map(|_| ())?;
        let last_seen = match Self::number_attr::<i64>(item, "last_heartbeat")? {
            Some(heartbeat) => heartbeat,
            None => Self::number_attr::<i64>(item, "updated_at")?.ok_or_else(|| {
                WorkflowError::Serialization("Missing last_heartbeat and updated_at".to_string())
            })?,
        };
        Ok((last_seen, scope, Self::item_to_execution(item)?))
    }

    /// The `status_scope` attribute (partition key of the `status_index`) of the executions of
    /// the caller's scope in `status`: `{tenant}#{namespace}#{STATUS}`. Computed from the scope
    /// and the status alone, so a status write sets it in the same `UpdateItem` without reading
    /// the item first (a sort key built from stored attributes could not be).
    fn status_scope(ctx: &RequestContext, status: &ExecutionStatus) -> Result<String, WorkflowError> {
        Ok(format!("{}{KEY_DELIMITER}{}", Self::tenant_namespace_key(ctx)?, status.as_sql_str()))
    }

    /// The `node_owner` attribute (partition key of the `node_index`) of the executions node
    /// `node_id` owns in the caller's scope: `{tenant}#{namespace}#{node_id}`. The scope parts
    /// contain no `#`, so the first two delimiters end them whatever the node id holds.
    ///
    /// # Errors
    /// `InvalidDefinition` for a node id over [`MAX_NODE_ID_LEN`](super::MAX_NODE_ID_LEN): the
    /// key is a GSI partition key, limited to 2048 bytes, and every path that builds it (create,
    /// claim, release, the node filter) checks the id here.
    fn node_owner(ctx: &RequestContext, node_id: &str) -> Result<String, WorkflowError> {
        require_node_id(node_id)?;
        Ok(format!("{}{KEY_DELIMITER}{node_id}", Self::tenant_namespace_key(ctx)?))
    }

    /// The partition of the recovery index for `status` and shard number `shard`.
    fn recovery_shard_key(status: &ExecutionStatus, shard: u64) -> String {
        format!("{}#{}", status.as_sql_str(), shard)
    }

    /// The shard cursors a stale-scan token names, validated against the query: every cursor's
    /// shard must be a shard of a wanted status (each at most once), and a cursor with a
    /// position must be the key of an execution that hashes to that shard, with a heartbeat
    /// that is a number and a tenant and namespace that form a table key and, with `only_scope`,
    /// are that scope. Anything else is the shared malformed-token error (`INVALID_ARGUMENT`),
    /// never a DynamoDB validation error. A shard without a cursor in a continuation token is
    /// finished.
    fn stale_cursors(
        key: &[u8],
        only_scope: Option<(&str, &str)>,
        wanted: &[ExecutionStatus],
    ) -> Result<Vec<StaleCursor>, WorkflowError> {
        let mut cursors: Vec<StaleCursor> = Vec::new();
        for group in decode_key_groups(key, STALE_CURSOR_FIELDS)? {
            let [shard, heartbeat, tenant, namespace, execution_id] =
                <[String; STALE_CURSOR_FIELDS]>::try_from(group).map_err(|_| malformed_token())?;
            let is_wanted_shard = wanted.iter().any(|status| {
                (0..RECOVERY_SHARDS).any(|number| Self::recovery_shard_key(status, number) == shard)
            });
            if !is_wanted_shard || cursors.iter().any(|cursor| cursor.shard == shard) {
                return Err(malformed_token());
            }
            let after = if heartbeat.is_empty() {
                None
            } else {
                if let Some((scope_tenant, scope_namespace)) = only_scope {
                    // tenant-source: the scope the scan was asked for, compared with the token's.
                    let scope = RequestContext::new_without_auth(
                        scope_tenant.to_string(),
                        scope_namespace.to_string(),
                    );
                    require_token_scope(&scope, &tenant, &namespace)?;
                }
                // tenant-source: the scope the page token names, checked as a key below.
                let scope = RequestContext::new_without_auth(tenant.clone(), namespace.clone());
                Self::composite_key(&scope, &execution_id).map_err(|_| malformed_token())?;
                require_token_part("id", &execution_id)?;
                let hashes_here = wanted.iter().any(|status| {
                    Self::recovery_shard_key(status, stable_bucket(&execution_id, RECOVERY_SHARDS))
                        == shard
                });
                if !hashes_here {
                    return Err(malformed_token());
                }
                Some(StaleKey {
                    heartbeat: heartbeat.parse::<i64>().map_err(|_| malformed_token())?,
                    tenant,
                    namespace,
                    execution_id,
                })
            };
            cursors.push(StaleCursor { shard, after });
        }
        Ok(cursors)
    }

    /// The `recovery_shard` attribute of an execution in `status`: set while the execution is
    /// in flight, `None` (the attribute is removed, so the item leaves the index) otherwise.
    fn recovery_shard(status: &ExecutionStatus, execution_id: &str) -> Option<String> {
        is_in_flight(status).then(|| {
            Self::recovery_shard_key(status, stable_bucket(execution_id, RECOVERY_SHARDS))
        })
    }

    /// Helper: the item of a new PENDING execution.
    ///
    /// Every execution has a heartbeat from creation (as in the SQL backend) and, being
    /// PENDING, a `recovery_shard`: both key the `recovery_index`. `tenant_id` and `namespace`
    /// are kept separately so that the cross-tenant recovery scan need not split the composite
    /// key.
    fn execution_item(
        ctx: &RequestContext,
        execution_id: &str,
        (definition_id, definition_version): (&str, &str),
        input_json: String,
        node_id: Option<&str>,
        labels: &HashMap<String, String>,
        now_secs: i64,
    ) -> Result<Item, WorkflowError> {
        let number = |value: i64| AttributeValue::N(value.to_string());
        let text = |value: &str| AttributeValue::S(value.to_string());
        let pending = ExecutionStatus::ExecutionStatusPending;
        let mut item = HashMap::from([
            ("pk".to_string(), AttributeValue::S(Self::composite_key(ctx, execution_id)?)),
            ("sk".to_string(), text(EXECUTION_SORT_KEY)),
            ("execution_id".to_string(), text(execution_id)),
            ("definition_id".to_string(), text(definition_id)),
            ("definition_version".to_string(), text(definition_version)),
            // For the definition_index GSI; never changed after creation
            (
                "definition_ref".to_string(),
                AttributeValue::S(Self::definition_reference_key(ctx, definition_id, definition_version)?),
            ),
            ("status".to_string(), text(pending.as_sql_str())),
            ("input_json".to_string(), AttributeValue::S(input_json)),
            ("version".to_string(), number(1)),
            ("tenant_id".to_string(), text(ctx.tenant_id())),
            ("namespace".to_string(), text(ctx.namespace())),
            ("created_at".to_string(), number(now_secs)),
            ("updated_at".to_string(), number(now_secs)),
            ("last_heartbeat".to_string(), number(now_secs)),
            // The takeovers counted by claims (see `claim_stale_execution`); `not_before` is
            // absent until a claim sets it
            ("resume_attempts".to_string(), number(0)),
            // Sort key of the status_index and node_index GSIs: the creation time and the id,
            // never rewritten
            ("created_key".to_string(), AttributeValue::S(created_key(now_secs, execution_id))),
            // Partition key of the status_index GSI, rewritten by every status write
            ("status_scope".to_string(), AttributeValue::S(Self::status_scope(ctx, &pending)?)),
        ]);
        if let Some(shard) = Self::recovery_shard(&pending, execution_id) {
            item.insert("recovery_shard".to_string(), AttributeValue::S(shard));
        }
        if let Some(node) = node_id {
            item.insert("node_id".to_string(), text(node));
            // Partition key of the node_index GSI
            item.insert("node_owner".to_string(), AttributeValue::S(Self::node_owner(ctx, node)?));
        }
        if !labels.is_empty() {
            let labels = labels.iter().map(|(key, value)| (key.clone(), text(value))).collect();
            item.insert("labels".to_string(), AttributeValue::M(labels));
        }
        Ok(item)
    }

    /// Helper: the item of a definition.
    fn definition_item(
        ctx: &RequestContext,
        def: &WorkflowDefinition,
        schema_version: u32,
    ) -> Result<Item, WorkflowError> {
        let (pk, sk) = Self::definition_key(ctx, &def.id, &def.version)?;
        let now_secs = Utc::now().timestamp().to_string();
        Ok(HashMap::from([
            ("pk".to_string(), AttributeValue::S(pk)),
            ("sk".to_string(), AttributeValue::S(sk)),
            (
                "tenant_namespace".to_string(),
                AttributeValue::S(Self::tenant_namespace_key(ctx)?),
            ),
            // Sort key of the scope_index GSI: unique per version, never rewritten
            (
                "definition_order".to_string(),
                AttributeValue::S(Self::definition_order(&def.id, &def.version)),
            ),
            ("definition_id".to_string(), AttributeValue::S(def.id.clone())),
            ("version".to_string(), AttributeValue::S(def.version.clone())),
            ("name".to_string(), AttributeValue::S(def.name.clone())),
            (
                "definition_json".to_string(),
                AttributeValue::S(BASE64.encode(def.encode_to_vec())),
            ),
            ("created_at".to_string(), AttributeValue::N(now_secs.clone())),
            ("updated_at".to_string(), AttributeValue::N(now_secs)),
            ("schema_version".to_string(), AttributeValue::N(schema_version.to_string())),
        ]))
    }

    /// Helper: writes `item` to `table` in a transaction that requires the item at
    /// `(partition key, sort key)` of `parent_table` to exist, so that nothing is written for a
    /// missing parent (or one of another scope). Returns whether the item was written; `false`
    /// means the parent does not exist.
    async fn put_if_exists(
        &self,
        parent_table: String,
        (parent_pk, parent_sk): (String, String),
        table: &str,
        item: Item,
    ) -> Result<bool, WorkflowError> {
        let parent_check = ConditionCheck::builder()
            .table_name(parent_table)
            .key("pk", AttributeValue::S(parent_pk))
            .key("sk", AttributeValue::S(parent_sk))
            .condition_expression("attribute_exists(pk)")
            .build()
            .map_err(|e| WorkflowError::Storage(format!("Invalid condition check: {}", e)))?;
        let put = Put::builder()
            .table_name(table)
            .set_item(Some(item))
            .build()
            .map_err(|e| WorkflowError::Storage(format!("Invalid put: {}", e)))?;

        match self
            .client
            .transact_write_items()
            .transact_items(TransactWriteItem::builder().condition_check(parent_check).build())
            .transact_items(TransactWriteItem::builder().put(put).build())
            .send()
            .await
        {
            Ok(_) => Ok(true),
            // The parent check is the first transact item
            Err(e) if Self::first_check_failed(&e) => Ok(false),
            Err(e) => Err(WorkflowError::Storage(format!(
                "DynamoDB transact_write_items failed: {}",
                e
            ))),
        }
    }

    /// Writes the new step `item` of an execution in one transaction with the existence check
    /// of the execution, so that a missing or foreign execution never receives a step, and
    /// records the outcome in `operation`.
    async fn write_step(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        step_id: &str,
        item: Item,
        operation: Operation,
    ) -> Result<(), WorkflowError> {
        let parent = (Self::composite_key(ctx, execution_id)?, EXECUTION_SORT_KEY.to_string());
        let written = self
            .put_if_exists(self.executions_table(), parent, &self.step_executions_table(), item)
            .await;
        match written {
            Ok(true) => {
                operation.finish("success");
                Ok(())
            }
            Ok(false) => Err(WorkflowError::NotFound(format!(
                "Execution {} not found",
                execution_id
            ))),
            Err(e) => {
                error!(error = %e, execution_id = %execution_id, step_id = %step_id, "Failed to create step execution");
                operation.failed();
                Err(e)
            }
        }
    }

    /// Helper: the update expression of a status change: the status, its index keys, and the
    /// timestamps the new status implies. An in-flight status sets `recovery_shard` (bound as
    /// `:recovery_shard`), any other status removes it, which takes the item out of the
    /// recovery index. With `with_failure` (the exhaustion of a claim, see
    /// `claim_stale_execution`) the update also stores the reason, bound as `:error` under the
    /// name `#error` (`error` is a DynamoDB reserved word), and removes `node_id`.
    fn status_update_expression(status: &ExecutionStatus, with_failure: bool) -> String {
        let mut expression = String::from(
            "SET #status = :status, version = version + :one, updated_at = :now, \
             status_scope = :status_scope",
        );
        if with_failure {
            expression.push_str(", #error = :error");
        }
        if is_in_flight(status) {
            expression.push_str(", recovery_shard = :recovery_shard");
        }
        if *status == ExecutionStatus::ExecutionStatusRunning {
            expression.push_str(", last_heartbeat = :now, started_at = if_not_exists(started_at, :now)");
        }
        if matches!(
            status,
            ExecutionStatus::ExecutionStatusCompleted
                | ExecutionStatus::ExecutionStatusFailed
                | ExecutionStatus::ExecutionStatusCancelled
                | ExecutionStatus::ExecutionStatusTimedOut
        ) {
            expression.push_str(", completed_at = :now");
        }
        // Decision: a FINAL status also removes `node_owner` in this
        // same conditional UpdateItem, so the sparse node_index holds the in-flight executions of
        // a node only. Reason: `release_ownership` and a node-filtered listing would otherwise
        // read the node's whole history (every execution it ever ran) from the index, and a
        // release has nothing to do for a finished execution. The `node_id` attribute stays (the
        // execution still reports who ran it); only the index key goes. Rejected: keeping the
        // key and filtering by status (reads the history before it drops it) and a separate
        // cleanup write (not atomic, can be missed).
        let mut removed = Vec::new();
        if !is_in_flight(status) {
            removed.push("recovery_shard");
        }
        if is_final(status) {
            removed.push("node_owner");
        }
        // Decision: the exhaustion of a claim also clears the owner, so the node that last ran
        // the execution fails its next heartbeat (its condition needs `node_id`) and stops; the
        // stored reason already says why. Rejected: keeping `node_id` as "who ran it" (the
        // zombie's heartbeat would still match and keep a failed run alive).
        if with_failure {
            removed.push("node_id");
        }
        if !removed.is_empty() {
            expression.push_str(" REMOVE ");
            expression.push_str(&removed.join(", "));
        }
        expression
    }

    /// Helper: the update that moves an execution to `status` (see
    /// [`Self::status_update_expression`]), without its conditions; with `failure` it also
    /// stores that text as the execution's error.
    fn status_update(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        status: &ExecutionStatus,
        failure: Option<&str>,
    ) -> Result<UpdateItemFluentBuilder, WorkflowError> {
        let status_str = status.as_sql_str();
        let now_secs = Utc::now().timestamp();
        let mut update = self
            .client
            .update_item()
            .table_name(self.executions_table())
            .key("pk", AttributeValue::S(Self::composite_key(ctx, execution_id)?))
            .key("sk", AttributeValue::S(EXECUTION_SORT_KEY.to_string()))
            .update_expression(Self::status_update_expression(status, failure.is_some()))
            .expression_attribute_names("#status", "status")
            .expression_attribute_values(":status", AttributeValue::S(status_str.to_string()))
            .expression_attribute_values(":one", AttributeValue::N("1".to_string()))
            .expression_attribute_values(":now", AttributeValue::N(now_secs.to_string()))
            .expression_attribute_values(
                ":status_scope",
                AttributeValue::S(Self::status_scope(ctx, status)?),
            );
        if let Some(shard) = Self::recovery_shard(status, execution_id) {
            update = update.expression_attribute_values(":recovery_shard", AttributeValue::S(shard));
        }
        if let Some(failure) = failure {
            update = update
                .expression_attribute_names("#error", "error")
                .expression_attribute_values(":error", AttributeValue::S(failure.to_string()));
        }
        Ok(update)
    }

    /// Helper: the update that refreshes the heartbeat of an execution owned by `node_id`; its
    /// condition fails for another owner, for none, and for a missing execution.
    fn heartbeat_update(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        node_id: &str,
    ) -> Result<UpdateItemFluentBuilder, WorkflowError> {
        let now_secs = Utc::now().timestamp();
        Ok(self
            .client
            .update_item()
            .table_name(self.executions_table())
            .key("pk", AttributeValue::S(Self::composite_key(ctx, execution_id)?))
            .key("sk", AttributeValue::S(EXECUTION_SORT_KEY.to_string()))
            // Only the recovery index key (last_heartbeat) moves; the status and node indexes
            // are keyed by values a heartbeat never writes, so a sweep over them is stable
            .update_expression("SET last_heartbeat = :now, updated_at = :now")
            .condition_expression("attribute_exists(node_id) AND node_id = :node_id")
            .expression_attribute_values(":now", AttributeValue::N(now_secs.to_string()))
            .expression_attribute_values(":node_id", AttributeValue::S(node_id.to_string())))
    }

    /// Helper: the update of a takeover that resumes the execution ([`CLAIM_UPDATE`]): the new
    /// owner and the time before which the execution is not claimed again. The caller binds the
    /// new attempt count and the values the condition needs (`:now`, the cutoff, the expected
    /// count).
    fn resume_update(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        new_node_id: &str,
        not_before: i64,
    ) -> Result<UpdateItemFluentBuilder, WorkflowError> {
        Ok(self
            .client
            .update_item()
            .table_name(self.executions_table())
            .key("pk", AttributeValue::S(Self::composite_key(ctx, execution_id)?))
            .key("sk", AttributeValue::S(EXECUTION_SORT_KEY.to_string()))
            .update_expression(CLAIM_UPDATE)
            .expression_attribute_values(":node_id", AttributeValue::S(new_node_id.to_string()))
            .expression_attribute_values(":one", AttributeValue::N("1".to_string()))
            .expression_attribute_values(
                ":node_owner",
                AttributeValue::S(Self::node_owner(ctx, new_node_id)?),
            )
            .expression_attribute_values(":not_before", AttributeValue::N(not_before.to_string())))
    }

    /// Helper: the update that resets the attempt counter and the backoff of an execution owned
    /// by `node_id` once its `not_before` has passed: a heartbeat after the backoff proves the
    /// run outlived it. Its condition fails, harmlessly, for every beat before that. DynamoDB has
    /// no conditional expression inside one update, so this is a second write after the beat.
    fn backoff_reset_update(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        node_id: &str,
    ) -> Result<UpdateItemFluentBuilder, WorkflowError> {
        Ok(self
            .client
            .update_item()
            .table_name(self.executions_table())
            .key("pk", AttributeValue::S(Self::composite_key(ctx, execution_id)?))
            .key("sk", AttributeValue::S(EXECUTION_SORT_KEY.to_string()))
            .update_expression(BACKOFF_RESET_UPDATE)
            .condition_expression(BACKOFF_RESET_CONDITION)
            .expression_attribute_values(":zero", AttributeValue::N("0".to_string()))
            .expression_attribute_values(":now", AttributeValue::N(Utc::now().timestamp().to_string()))
            .expression_attribute_values(":node_id", AttributeValue::S(node_id.to_string())))
    }

    /// Helper: sends the backoff reset after a successful beat. A failed condition is the normal
    /// case (no backoff, or not passed yet); any other failure is logged and left for the next
    /// beat, which repeats the reset: the beat itself succeeded.
    async fn reset_backoff_after_beat(update: UpdateItemFluentBuilder, execution_id: &str) {
        match update.send().await {
            Ok(_) => {}
            Err(e) if Self::condition_failed(&e) => {}
            Err(e) => warn!(
                error = %e,
                execution_id = %execution_id,
                "Could not reset the resume attempts after a heartbeat; the next heartbeat retries"
            ),
        }
    }

    /// Helper: requires the execution item to exist, NOT to be in a final status, and with
    /// `expected_version` to have that version, for `update` to apply. The key embeds tenant
    /// and namespace; requiring the item keeps `update_item` from creating a phantom row for a
    /// missing or foreign execution. The final-status condition is the compare-and-set of
    /// [`is_final`](super::is_final): a finished execution is never written again (the SQL
    /// backend has the same predicate).
    fn require_execution_item(
        update: UpdateItemFluentBuilder,
        expected_version: Option<u64>,
    ) -> UpdateItemFluentBuilder {
        let placeholders: Vec<String> =
            (0..FINAL_STATUS_STRINGS.len()).map(|i| format!(":final{i}")).collect();
        let mut condition = format!(
            "attribute_exists(pk) AND NOT (#status IN ({}))",
            placeholders.join(", ")
        );
        let mut update = update.expression_attribute_names("#status", "status");
        for (placeholder, status) in placeholders.into_iter().zip(FINAL_STATUS_STRINGS) {
            update = update.expression_attribute_values(placeholder, AttributeValue::S(status.to_string()));
        }
        if let Some(version) = expected_version {
            condition.push_str(" AND version = :expected_version");
            update = update.expression_attribute_values(
                ":expected_version",
                AttributeValue::N(version.to_string()),
            );
        }
        update.condition_expression(condition)
    }

    /// The error for an execution update whose condition failed: `NotFound` if the execution
    /// is missing or belongs to another scope (both fail the same condition), otherwise
    /// `ConcurrentUpdate` with `conflict` (the version did not match, or the execution is
    /// already final).
    async fn explain_failed_condition(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        conflict: String,
    ) -> WorkflowError {
        if let Err(error) = self.get_execution(ctx, execution_id).await {
            return error;
        }
        WorkflowError::ConcurrentUpdate(conflict)
    }

    /// Helper: Convert DDB item to WorkflowDefinition
    fn item_to_definition(item: &Item) -> Result<WorkflowDefinition, WorkflowError> {
        let encoded = item
            .get("definition_json")
            .and_then(|v| v.as_s().ok())
            .ok_or_else(|| WorkflowError::Serialization("Missing definition_json".to_string()))?;
        let bytes = BASE64
            .decode(encoded)
            .map_err(|e| WorkflowError::Serialization(e.to_string()))?;
        WorkflowDefinition::decode(bytes.as_slice())
            .map_err(|e| WorkflowError::Serialization(e.to_string()))
    }

    /// Helper: Convert DDB item to WorkflowExecution
    fn item_to_execution(item: &Item) -> Result<WorkflowExecution, WorkflowError> {
        let execution_id = item
            .get("execution_id")
            .and_then(|v| v.as_s().ok())
            .ok_or_else(|| WorkflowError::Serialization("Missing execution_id".to_string()))?
            .clone();

        let definition_id = item
            .get("definition_id")
            .and_then(|v| v.as_s().ok())
            .ok_or_else(|| WorkflowError::Serialization("Missing definition_id".to_string()))?
            .clone();

        let definition_version = item
            .get("definition_version")
            .and_then(|v| v.as_s().ok())
            .ok_or_else(|| WorkflowError::Serialization("Missing definition_version".to_string()))?
            .clone();

        let status_str = item
            .get("status")
            .and_then(|v| v.as_s().ok())
            .ok_or_else(|| WorkflowError::Serialization("Missing status".to_string()))?;
        let status = ExecutionStatus::from_sql_str(status_str)? as i32;

        let current_step_id = Self::optional_string_attr(item, "current_step_id")?;
        let input = Self::json_attr_to_value(item, "input_json")?;
        let output = Self::json_attr_to_value(item, "output_json")?;
        let error = Self::optional_string_attr(item, "error")?;
        let node_id = Self::optional_string_attr(item, "node_id")?;
        let labels = Self::labels_attr(item)?;
        let last_heartbeat = Self::number_attr::<i64>(item, "last_heartbeat")?
            .map(|seconds| prost_types::Timestamp { seconds, nanos: 0 });
        let not_before = Self::number_attr::<i64>(item, "not_before")?
            .map(|seconds| prost_types::Timestamp { seconds, nanos: 0 });
        let resume_attempts = Self::number_attr::<u32>(item, "resume_attempts")?.unwrap_or(0);

        Ok(WorkflowExecution {
            resume_attempts,
            not_before,
            execution_id,
            definition_id,
            definition_version,
            status,
            current_step_id,
            input,
            output,
            error,
            node_id,
            labels,
            last_heartbeat,
            ..Default::default()
        })
    }

    /// Helper: Convert DDB item to StepExecution
    fn item_to_step_execution(item: &Item) -> Result<StepExecution, WorkflowError> {
        let step_execution_id = item
            .get("step_execution_id")
            .and_then(|v| v.as_s().ok())
            .ok_or_else(|| WorkflowError::Serialization("Missing step_execution_id".to_string()))?
            .clone();

        let execution_id = item
            .get("execution_id")
            .and_then(|v| v.as_s().ok())
            .ok_or_else(|| WorkflowError::Serialization("Missing execution_id".to_string()))?
            .clone();

        let step_id = item
            .get("step_id")
            .and_then(|v| v.as_s().ok())
            .ok_or_else(|| WorkflowError::Serialization("Missing step_id".to_string()))?
            .clone();

        let status_str = item
            .get("status")
            .and_then(|v| v.as_s().ok())
            .ok_or_else(|| WorkflowError::Serialization("Missing status".to_string()))?;
        let status = StepStatus::from_sql_str(status_str)? as i32;

        let input = Self::json_attr_to_value(item, "input_json")?;
        let output = Self::json_attr_to_value(item, "output_json")?;

        let error = Self::optional_string_attr(item, "error")?;
        let attempt = Self::number_attr::<u32>(item, "attempt")?.unwrap_or(1);

        Ok(StepExecution {
            step_execution_id,
            execution_id,
            step_id,
            status,
            input,
            output,
            error,
            attempt,
            ..Default::default()
        })
    }

    /// Helper: the item of a new RUNNING step execution.
    fn step_item(
        ctx: &RequestContext,
        execution_id: &str,
        step_execution_id: &str,
        step_id: &str,
        input_json: String,
        attempt: u32,
    ) -> Result<Item, WorkflowError> {
        Ok(HashMap::from([
            (
                "pk".to_string(),
                AttributeValue::S(Self::composite_key(ctx, execution_id)?),
            ),
            (
                "sk".to_string(),
                AttributeValue::S(format!("STEP#{}", step_execution_id)),
            ),
            (
                "step_execution_id".to_string(),
                AttributeValue::S(step_execution_id.to_string()),
            ),
            ("execution_id".to_string(), AttributeValue::S(execution_id.to_string())),
            ("step_id".to_string(), AttributeValue::S(step_id.to_string())),
            ("status".to_string(), AttributeValue::S("RUNNING".to_string())),
            ("input_json".to_string(), AttributeValue::S(input_json)),
            ("attempt".to_string(), AttributeValue::N(attempt.to_string())),
            (
                "started_at".to_string(),
                AttributeValue::N(Utc::now().timestamp().to_string()),
            ),
        ]))
    }

    /// Helper: the update expression and values that complete a step execution with `status`
    /// and the optional `output` and `error`.
    fn step_completion(
        status: StepStatus,
        output: Option<Value>,
        error: Option<String>,
    ) -> Result<(String, Item), WorkflowError> {
        let mut expression = "SET #status = :status, completed_at = :now".to_string();
        let mut values = HashMap::from([
            (":status".to_string(), AttributeValue::S(status.as_sql_str().to_string())),
            (":now".to_string(), AttributeValue::N(Utc::now().timestamp().to_string())),
        ]);
        if let Some(output) = output {
            check_json_value(&output)?;
            let output_json = serde_json::to_string(&output)
                .map_err(|e| WorkflowError::Serialization(e.to_string()))?;
            expression.push_str(", output_json = :output");
            values.insert(":output".to_string(), AttributeValue::S(output_json));
        }
        if let Some(error) = error {
            // `error` is a DynamoDB reserved word: the caller binds `#error` (only when a text
            // is given, DynamoDB rejects a name no expression uses)
            expression.push_str(", #error = :error");
            values.insert(":error".to_string(), AttributeValue::S(error));
        }
        Ok((expression, values))
    }

    /// Helper: up to `want` step items of an execution strictly after the step execution id
    /// `after`, in sort-key order (`STEP#{step execution id}`), from a strongly consistent query
    /// on its partition (which holds only `STEP#` items). The continuation is a range condition
    /// on the sort key, not an `ExclusiveStartKey`.
    async fn step_items(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        after: Option<&str>,
        want: usize,
    ) -> Result<Read, WorkflowError> {
        let pk = Self::composite_key(ctx, execution_id)?;
        let key_condition = match after {
            Some(_) => "pk = :pk AND sk > :after",
            None => "pk = :pk AND begins_with(sk, :sk_prefix)",
        };
        let mut spec = QuerySpec::new(self.step_executions_table(), key_condition)
            .consistent()
            .value(":pk", AttributeValue::S(pk));
        spec = match after {
            Some(step_execution_id) => spec.value(
                ":after",
                AttributeValue::S(format!("{STEP_SORT_PREFIX}{step_execution_id}")),
            ),
            None => spec.value(":sk_prefix", AttributeValue::S(STEP_SORT_PREFIX.to_string())),
        };
        query_items(self.client.clone(), spec, None, want).await
    }

    /// Helper: the query that lists the executions of ONE index partition in `created_key`
    /// order: the executions of the scope in one status (`status_index`, partition
    /// `status_scope`) or the executions of one node (`node_index`, partition `node_owner`).
    /// `statuses` (only for the node partition, whose items have any status) and
    /// `definition_id` are filters, repeated by [`query_items`] until the page is full or its
    /// round cap is hit. The continuation after the `created_key` `after` is a RANGE condition
    /// on the immutable sort key, so a cursor never names an item that has to still exist: an
    /// execution that changed status or owner since the previous page cannot invalidate it.
    fn execution_query(
        &self,
        (index, attribute, partition): (&'static str, &'static str, String),
        statuses: &[ExecutionStatus],
        definition_id: Option<&str>,
        after: Option<&str>,
    ) -> QuerySpec {
        let mut key_condition = format!("{attribute} = :partition");
        if after.is_some() {
            key_condition.push_str(" AND created_key > :after");
        }
        let mut spec = QuerySpec::new(self.executions_table(), key_condition)
            .index(index)
            .value(":partition", AttributeValue::S(partition));
        if let Some(after) = after {
            spec = spec.value(":after", AttributeValue::S(after.to_string()));
        }
        let mut filters = Vec::new();
        if !statuses.is_empty() {
            let names: Vec<String> = (0..statuses.len()).map(|number| format!(":status{number}")).collect();
            filters.push(format!("#status IN ({})", names.join(", ")));
            spec = spec.name("#status", "status");
            for (name, status) in names.into_iter().zip(statuses) {
                spec = spec.value(name, AttributeValue::S(status.as_sql_str().to_string()));
            }
        }
        if let Some(definition_id) = definition_id {
            filters.push("definition_id = :definition_id".to_string());
            spec = spec.value(":definition_id", AttributeValue::S(definition_id.to_string()));
        }
        if filters.is_empty() {
            spec
        } else {
            spec.filter(filters.join(" AND "))
        }
    }

    /// Helper: the streams (one per queried partition) of an execution listing, each read up to
    /// `want` items after the `created_key` `after`: one per status in `statuses` without a
    /// `node_id`, or the single stream of the node's executions in any of `statuses`. The
    /// streams are merged by [`merge`] into one (creation time, execution id) order, the SQL
    /// order.
    async fn execution_streams(
        &self,
        ctx: &RequestContext,
        statuses: &[ExecutionStatus],
        (node_id, definition_id): (Option<&str>, Option<&str>),
        after: Option<&str>,
        want: usize,
    ) -> Result<Vec<Stream<String, Item>>, WorkflowError> {
        let specs: Vec<QuerySpec> = match node_id {
            Some(node_id) => {
                let partition = (NODE_INDEX, "node_owner", Self::node_owner(ctx, node_id)?);
                vec![self.execution_query(partition, statuses, definition_id, after)]
            }
            None => statuses
                .iter()
                .map(|status| -> Result<QuerySpec, WorkflowError> {
                    let partition = (STATUS_INDEX, "status_scope", Self::status_scope(ctx, status)?);
                    Ok(self.execution_query(partition, &[], definition_id, after))
                })
                .collect::<Result<_, _>>()?,
        };
        let jobs: Vec<_> = specs
            .into_iter()
            .map(|spec| {
                let client = self.client.clone();
                async move { query_items(client, spec, None, want).await.map(execution_stream) }
            })
            .collect();
        run_bounded(jobs, RECOVERY_QUERY_CONCURRENCY).await
    }

    /// Helper: the primary keys of the executions in partition `shard` of the recovery index
    /// whose heartbeat is older than `cutoff` (UNIX seconds), ordered by (heartbeat, table
    /// key), strictly after `start` (a heartbeat and table key) and at most `want` of them, and
    /// not backed off at `now`. The index projects the keys and `not_before`. With `pk_prefix` the entries of other scopes are dropped here,
    /// so they are never read from the table.
    async fn query_recovery_shard(
        client: DynamoDbClient,
        table_name: String,
        shard: String,
        (now, cutoff): (i64, i64),
        after: Option<StaleKey>,
        pk_prefix: Option<String>,
        want: usize,
    ) -> Result<Stream<StaleKey, ()>, WorkflowError> {
        // A cursor at or past the cutoff is outside the key condition, which DynamoDB rejects;
        // nothing in this shard can follow it (the cutoff is exclusive and the keys after it
        // are not smaller), so the shard has ended.
        if after.as_ref().is_some_and(|key| key.heartbeat >= cutoff) {
            return Ok(Stream { items: Vec::new(), horizon: None });
        }
        let spec = QuerySpec::new(table_name, "recovery_shard = :shard AND last_heartbeat < :cutoff")
            .index(RECOVERY_INDEX)
            // A backed-off execution is dropped here, before its table read (the index projects
            // `not_before` for this)
            .filter("attribute_not_exists(not_before) OR not_before <= :now".to_string())
            .value(":shard", AttributeValue::S(shard.clone()))
            .value(":cutoff", AttributeValue::N(cutoff.to_string()))
            .value(":now", AttributeValue::N(now.to_string()))
            .pk_prefix(pk_prefix);
        // The cursor is the key of the last entry of this shard that a previous page returned:
        // a key DynamoDB itself returned
        let start = after.map(|key| {
            HashMap::from([
                ("recovery_shard".to_string(), AttributeValue::S(shard.clone())),
                ("last_heartbeat".to_string(), AttributeValue::N(key.heartbeat.to_string())),
                ("pk".to_string(), AttributeValue::S(key.pk())),
                ("sk".to_string(), AttributeValue::S(EXECUTION_SORT_KEY.to_string())),
            ])
        });
        let read = query_items(client, spec, start, want).await?;
        // A `LastEvaluatedKey` (or an entry) without a readable heartbeat and table key is an
        // error, not a stream that silently ends: the horizon decides where the merge may stop
        // and what the next token says, so ignoring it would drop the rest of the shard
        let key_of = |item: &Item| {
            StaleKey::from_item(item).ok_or_else(|| {
                error!(shard = %shard, "Recovery index entry without last_heartbeat or pk");
                WorkflowError::Storage(
                    "DynamoDB recovery index returned a key without last_heartbeat".to_string(),
                )
            })
        };
        Ok(Stream {
            horizon: read.resume.as_ref().map(key_of).transpose()?,
            items: read
                .items
                .iter()
                .map(|item| key_of(item).map(|key| (key, ())))
                .collect::<Result<_, _>>()?,
        })
    }

    /// Helper: the execution item at partition key `pk`, read with a strongly consistent read;
    /// `None` if it is gone.
    async fn read_candidate(
        client: DynamoDbClient,
        table_name: String,
        pk: String,
    ) -> Result<Option<Item>, WorkflowError> {
        client
            .get_item()
            .table_name(&table_name)
            .consistent_read(true)
            .key("pk", AttributeValue::S(pk))
            .key("sk", AttributeValue::S(EXECUTION_SORT_KEY.to_string()))
            .send()
            .await
            .map(|result| result.item().cloned())
            .map_err(|e| {
                error!(error = %e, "Failed to read a stale execution candidate");
                WorkflowError::Storage(format!("DynamoDB get_item failed: {}", e))
            })
    }

    /// Helper: one page of the recovery index entries that nominate executions as stale, up to
    /// `limit` of them in the merged (heartbeat, tenant, namespace, execution id) order, and the
    /// cursors to continue with (`None` when nothing follows).
    ///
    /// Every shard of every wanted status is one query, run a bounded number at a time, each
    /// reading `limit + 1` entries after its own cursor (`cursors`; `None` starts every shard,
    /// and in a continuation a shard without a cursor is finished). The streams are merged by
    /// [`merge`]. The cursor of a shard after the page is the key of the last entry of that
    /// shard the page returned, or, if the shard returned none and was cut short, the
    /// `LastEvaluatedKey` DynamoDB gave it: always a key DynamoDB itself returned. Decision:
    /// per-shard cursors, rejecting a single merged position, which depends
    /// on a seek to a key that may not exist and on the order of entries with equal keys. With
    /// `only_scope` the entries of other scopes are dropped inside the shard query, so their
    /// items are never read.
    async fn recovery_page(
        &self,
        statuses: &[ExecutionStatus],
        (now, cutoff): (i64, i64),
        only_scope: Option<(&str, &str)>,
        cursors: Option<Vec<StaleCursor>>,
        limit: usize,
    ) -> Result<(Vec<StaleKey>, Option<Vec<StaleCursor>>), WorkflowError> {
        let scope_prefix = only_scope
            .map(|(tenant_id, namespace)| {
                // tenant-source: the scope the scan was asked for.
                let scope = RequestContext::new_without_auth(
                    tenant_id.to_string(),
                    namespace.to_string(),
                );
                Self::composite_key(&scope, "")
            })
            .transpose()?;
        let cursors = cursors.unwrap_or_else(|| {
            statuses
                .iter()
                .flat_map(|status| {
                    (0..RECOVERY_SHARDS).map(move |number| StaleCursor {
                        shard: Self::recovery_shard_key(status, number),
                        after: None,
                    })
                })
                .collect()
        });

        let want = overfetch_limit(limit);
        let queries: Vec<_> = cursors
            .iter()
            .enumerate()
            .map(|(index, cursor)| {
                let query = Self::query_recovery_shard(
                    self.client.clone(),
                    self.executions_table(),
                    cursor.shard.clone(),
                    (now, cutoff),
                    cursor.after.clone(),
                    scope_prefix.clone(),
                    want,
                );
                async move { query.await.map(|stream| (index, stream)) }
            })
            .collect();
        let mut read = run_bounded(queries, RECOVERY_QUERY_CONCURRENCY).await?;
        read.sort_by_key(|(index, _)| *index);
        let merged = merge(read.into_iter().map(|(_, stream)| stream).collect(), limit);

        let next = merged.more.then(|| next_stale_cursors(&cursors, &merged.streams));
        Ok((merged.emitted.into_iter().map(|(key, ())| key).collect(), next))
    }

    /// The token key of stale-scan cursors: per cursor `[shard, heartbeat ("" before the first
    /// entry of the shard), tenant, namespace, execution id]`.
    fn stale_token_key(cursors: &[StaleCursor]) -> Vec<u8> {
        let heartbeats: Vec<String> = cursors
            .iter()
            .map(|cursor| cursor.after.as_ref().map(|key| key.heartbeat.to_string()).unwrap_or_default())
            .collect();
        let mut fields: Vec<&str> = Vec::with_capacity(cursors.len() * STALE_CURSOR_FIELDS);
        for (cursor, heartbeat) in cursors.iter().zip(&heartbeats) {
            let (tenant, namespace, execution_id) = cursor.after.as_ref().map_or(("", "", ""), |key| {
                (key.tenant.as_str(), key.namespace.as_str(), key.execution_id.as_str())
            });
            fields.extend([cursor.shard.as_str(), heartbeat.as_str(), tenant, namespace, execution_id]);
        }
        encode_key(&fields)
    }

    /// Helper: reads the nominated executions from the table (the page only, never the whole
    /// scan) and keeps those that are still in one of `statuses` with a heartbeat older than
    /// `cutoff`, in the order of `candidates`. An item that cannot be converted is skipped with a
    /// warning. A candidate that is gone or no longer stale is dropped, so the result can be
    /// shorter than `candidates`.
    async fn confirmed_stale(
        &self,
        candidates: &[StaleKey],
        statuses: &[ExecutionStatus],
        (now, cutoff): (i64, i64),
    ) -> Result<Vec<(RequestContext, WorkflowExecution)>, WorkflowError> {
        let reads: Vec<_> = candidates
            .iter()
            .map(|candidate| {
                Self::read_candidate(self.client.clone(), self.executions_table(), candidate.pk())
            })
            .collect();
        let items = run_bounded(reads, CANDIDATE_READ_CONCURRENCY).await?;

        let wanted: BTreeSet<&str> = statuses.iter().map(|status| status.as_sql_str()).collect();
        let mut stale = Vec::new();
        for item in items.into_iter().flatten() {
            // The index may lag the table: a backoff set since is checked on the item itself
            let backed_off = matches!(Self::number_attr::<i64>(&item, "not_before"), Ok(Some(until)) if until > now);
            let still_in_flight = wanted.contains(Self::string_attr(&item, "status"));
            let id = Self::string_attr(&item, "execution_id");
            let entry = skip_unreadable("execution", id, Self::stale_entry(&item));
            stale.extend(entry.filter(|(last_seen, _, _)| {
                still_in_flight && !backed_off && *last_seen < cutoff
            }));
        }
        // The reads finish in any order; the page keeps the order of the index
        let rank: HashMap<String, usize> = candidates
            .iter()
            .enumerate()
            .map(|(rank, candidate)| (candidate.pk(), rank))
            .collect();
        let rank_of = |scope: &RequestContext, execution: &WorkflowExecution| {
            Self::composite_key(scope, &execution.execution_id)
                .ok()
                .and_then(|pk| rank.get(&pk).copied())
                .unwrap_or(usize::MAX)
        };
        stale.sort_by_cached_key(|(_, scope, execution)| rank_of(scope, execution));
        Ok(stale.into_iter().map(|(_, scope, execution)| (scope, execution)).collect())
    }

    /// Helper: up to [`RELEASE_PAGE_SIZE`] RUNNING executions owned by `node_id` in the caller's
    /// scope, from the eventually consistent `node_index`, continuing at `resume` (the
    /// `LastEvaluatedKey` DynamoDB returned with the previous page, never a synthesized key),
    /// and the `LastEvaluatedKey` to continue at, `None` when the node's partition ended.
    async fn running_of_node(
        &self,
        ctx: &RequestContext,
        node_id: &str,
        resume: Option<Item>,
    ) -> Result<Read, WorkflowError> {
        let running = [ExecutionStatus::ExecutionStatusRunning];
        let partition = (NODE_INDEX, "node_owner", Self::node_owner(ctx, node_id)?);
        let spec = self.execution_query(partition, &running, None, None);
        query_items(self.client.clone(), spec, resume, RELEASE_PAGE_SIZE).await
    }

    /// Helper: releases one execution if it is still RUNNING and owned by `node_id`: removes
    /// the owner (and with it the item's `node_index` entry) and resets the heartbeat to the
    /// epoch, which keeps the item in the `recovery_index` with the oldest possible key. The
    /// resume attempts are reset to 0 and the backoff removed: a graceful stop is not a failure.
    /// Returns whether the execution was released; `false` means it changed hands or finished
    /// since the index was read.
    async fn release_item(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        node_id: &str,
    ) -> Result<bool, WorkflowError> {
        let result = self
            .client
            .update_item()
            .table_name(self.executions_table())
            .key("pk", AttributeValue::S(Self::composite_key(ctx, execution_id)?))
            .key("sk", AttributeValue::S(EXECUTION_SORT_KEY.to_string()))
            .update_expression(
                "SET last_heartbeat = :epoch, updated_at = :now, version = version + :one, \
                 resume_attempts = :zero REMOVE node_id, node_owner, not_before",
            )
            .condition_expression("attribute_exists(pk) AND #status = :running AND node_id = :node_id")
            .expression_attribute_names("#status", "status")
            .expression_attribute_values(":epoch", AttributeValue::N("0".to_string()))
            .expression_attribute_values(":zero", AttributeValue::N("0".to_string()))
            .expression_attribute_values(":now", AttributeValue::N(Utc::now().timestamp().to_string()))
            .expression_attribute_values(":one", AttributeValue::N("1".to_string()))
            .expression_attribute_values(":node_id", AttributeValue::S(node_id.to_string()))
            .expression_attribute_values(
                ":running",
                AttributeValue::S(ExecutionStatus::ExecutionStatusRunning.as_sql_str().to_string()),
            )
            .send()
            .await;
        match result {
            Ok(_) => Ok(true),
            Err(e) if Self::condition_failed(&e) => Ok(false),
            Err(e) => {
                error!(error = %e, execution_id = %execution_id, "Failed to release execution");
                Err(WorkflowError::Storage(format!(
                    "DynamoDB update_item failed: {}",
                    e
                )))
            }
        }
    }
}

#[async_trait]
impl WorkflowStorage for DynamoDBWorkflowStorage {
    async fn save_definition(
        &self,
        ctx: &RequestContext,
        def: &WorkflowDefinition,
    ) -> Result<(), WorkflowError> {
        let operation = Operation::start("save_definition");
        let item = Self::definition_item(ctx, def, self.schema_version)?;
        // Step, branch and map item ids must be unique (see `validate_definition`)
        validate_definition(def)?;

        match self
            .client
            .put_item()
            .table_name(self.definitions_table())
            .set_item(Some(item))
            .send()
            .await
        {
            Ok(_) => {
                operation.finish("success");
                Ok(())
            }
            Err(e) => {
                error!(error = %e, "Failed to save workflow definition");
                operation.failed();
                Err(WorkflowError::Storage(format!(
                    "DynamoDB put_item failed: {}",
                    e
                )))
            }
        }
    }

    async fn get_definition(
        &self,
        ctx: &RequestContext,
        id: &str,
        version: &str,
    ) -> Result<WorkflowDefinition, WorkflowError> {
        let (pk, sk) = Self::definition_key(ctx, id, version)?;
        match self.get_item(self.definitions_table(), pk, &sk).await? {
            Some(item) => Self::item_to_definition(&item),
            None => Err(WorkflowError::NotFound(format!(
                "Definition {}:{} not found",
                id, version
            ))),
        }
    }

    /// One page of the versions of a definition: a strongly consistent `Query` on the
    /// definition's partition with `Limit`: `sk > :after` after a token (a range condition on
    /// the immutable sort key, not an `ExclusiveStartKey`, so a version deleted between pages
    /// cannot invalidate the cursor) and `begins_with(sk, "DEF#")` for the first page; the order
    /// is the sort key, `DEF#{version}`, in byte order. The token's key is
    /// `[tenant, namespace, id, version]`.
    async fn list_definition_versions(
        &self,
        ctx: &RequestContext,
        id: &str,
        page: PageRequest,
    ) -> Result<Page<String>, WorkflowError> {
        Self::definition_partition(ctx, id)?;
        let (tenant_id, namespace) = require_scope(ctx)?;
        let (limit, after) = page.resolve()?;
        let start = after
            .map(|key| -> Result<String, WorkflowError> {
                let fields = scoped_fields(ctx, &key, 2)?;
                // The token must name this definition and a version that could be stored
                if fields[0] != id {
                    return Err(malformed_token());
                }
                Self::definition_sort_key(&fields[1]).map_err(|_| malformed_token())
            })
            .transpose()?;
        let read = self
            .definition_sort_keys(ctx, id, start.as_deref(), overfetch_limit(limit))
            .await?;
        let sort_keys: Vec<String> = read
            .items
            .iter()
            .map(|item| Self::string_attr(item, "sk").to_string())
            .collect();
        let page = Page::from_overfetch(sort_keys, limit, |sort_key| {
            let version = sort_key.strip_prefix(DEFINITION_SORT_PREFIX).unwrap_or_default();
            encode_key(&[tenant_id, namespace, id, version])
        });
        Ok(map_page(page, |sort_key| {
            sort_key.strip_prefix(DEFINITION_SORT_PREFIX).map(str::to_string)
        }))
    }

    /// One page of the definitions of the scope from the scope index, in (id, version) byte
    /// order (the index is keyed by the partition key, which ends in the id, and the table
    /// sort key `DEF#{version}` orders the versions of one id). The name prefix is a
    /// `FilterExpression` that [`query_items`] repeats until `limit + 1` definitions matched
    /// or the scope ended. The token's key is `[tenant, namespace, id, version]`.
    async fn list_definitions(
        &self,
        ctx: &RequestContext,
        name_prefix: Option<&str>,
        page: PageRequest,
    ) -> Result<Page<WorkflowDefinition>, WorkflowError> {
        let operation = Operation::start("list_definitions");
        let (tenant_id, namespace) = require_scope(ctx)?;
        let (limit, after) = page.resolve()?;
        let after = after
            .map(|key| -> Result<String, WorkflowError> {
                let fields = scoped_fields(ctx, &key, 2)?;
                Self::definition_token_position(&fields)
            })
            .transpose()?;
        let read = self
            .definition_items(ctx, name_prefix, after, overfetch_limit(limit))
            .await?;
        // One stream through the shared merge: a read that was cut short (round cap) still
        // yields a cursor (the position DynamoDB reached), the short-page rule
        let order = |item: &Item| Self::string_attr(item, "definition_order").to_string();
        let stream = Stream {
            horizon: read.resume.as_ref().map(order),
            items: read.items.into_iter().map(|item| (order(&item), item)).collect(),
        };
        let merged = merge(vec![stream], limit);
        let next = match merged.position.as_deref().and_then(|order| order.split_once(KEY_DELIMITER)) {
            Some((id, version)) => Some(encode_token(&encode_key(&[tenant_id, namespace, id, version]))),
            None => None,
        };
        let items = merged
            .emitted
            .into_iter()
            .filter_map(|(_, item)| {
                let id = Self::string_attr(&item, "pk").to_string();
                skip_unreadable("definition", &id, Self::item_to_definition(&item))
            })
            .collect();

        operation.finish("success");
        Ok(Page { items, next })
    }

    async fn delete_definition(
        &self,
        ctx: &RequestContext,
        id: &str,
        version: &str,
    ) -> Result<(), WorkflowError> {
        let operation = Operation::start("delete_definition");
        let pk = Self::definition_partition(ctx, id)?;
        // An empty version deletes every version, like the SQL backend
        let versions = if version.is_empty() {
            self.all_definition_versions(ctx, id).await?
        } else {
            vec![version.to_string()]
        };

        // Refuse before deleting anything, so a refused call leaves every version in place. The
        // SQL backend gets this from a foreign key; here it is a check against an eventually
        // consistent index followed by the delete, so an execution created between the two (or
        // not yet visible in the index) can still end up referencing a deleted definition. That
        // execution keeps its stored state; a later `execute_from_state` finds no definition.
        // Not made atomic on purpose: that would need a reference marker on every definition.
        for referenced_version in &versions {
            if self.definition_is_referenced(ctx, id, referenced_version).await? {
                operation.finish("referenced");
                return Err(WorkflowError::InvalidDefinition(format!(
                    "Definition {}:{} is still referenced by executions and cannot be deleted",
                    id, referenced_version
                )));
            }
        }

        for sort_key in versions
            .iter()
            .map(|version| Self::definition_sort_key(version))
            .collect::<Result<Vec<_>, _>>()?
        {
            let deleted = self
                .client
                .delete_item()
                .table_name(self.definitions_table())
                .key("pk", AttributeValue::S(pk.clone()))
                .key("sk", AttributeValue::S(sort_key))
                .send()
                .await;
            if let Err(e) = deleted {
                error!(error = %e, definition_id = %id, version = %version, "Failed to delete definition");
                operation.failed();
                return Err(WorkflowError::Storage(format!(
                    "DynamoDB delete_item failed: {}",
                    e
                )));
            }
        }
        operation.finish("success");
        Ok(())
    }

    async fn create_execution_with_node(
        &self,
        ctx: &RequestContext,
        definition_id: &str,
        definition_version: &str,
        input: Value,
        labels: HashMap<String, String>,
        node_id: Option<&str>,
    ) -> Result<String, WorkflowError> {
        let operation = Operation::start("create_execution");
        let execution_id = self.ids.next();

        check_json_value(&input)?;
        let input_json = serde_json::to_string(&input)
            .map_err(|e| WorkflowError::Serialization(e.to_string()))?;

        let item = Self::execution_item(
            ctx,
            &execution_id,
            (definition_id, definition_version),
            input_json,
            node_id,
            &labels,
            Utc::now().timestamp(),
        )?;

        // The definition must exist in the caller's scope (the SQL backend has a foreign key);
        // checking it in the same transaction as the write leaves no window for a delete
        let definition_key = Self::definition_key(ctx, definition_id, definition_version)?;
        let written = self
            .put_if_exists(self.definitions_table(), definition_key, &self.executions_table(), item)
            .await
            .inspect_err(|e| {
                error!(error = %e, execution_id = %execution_id, "Failed to create execution");
            });
        match written {
            Ok(true) => {
                operation.finish("success");
                Ok(execution_id)
            }
            Ok(false) => Err(WorkflowError::NotFound(format!(
                "Definition {}:{} not found",
                definition_id, definition_version
            ))),
            Err(e) => {
                operation.failed();
                Err(e)
            }
        }
    }

    async fn get_execution(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
    ) -> Result<WorkflowExecution, WorkflowError> {
        let operation = Operation::start("get_execution");
        let pk = Self::composite_key(ctx, execution_id)?;

        match self
            .get_item(self.executions_table(), pk, EXECUTION_SORT_KEY)
            .await
        {
            Ok(Some(item)) => {
                let execution = Self::item_to_execution(&item)?;
                operation.finish("found");
                Ok(execution)
            }
            Ok(None) => {
                operation.finish("not_found");
                Err(WorkflowError::NotFound(format!(
                    "Execution {} not found",
                    execution_id
                )))
            }
            Err(e) => {
                operation.failed();
                Err(e)
            }
        }
    }

    async fn update_execution_status_with_version(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        status: ExecutionStatus,
        expected_version: Option<u64>,
    ) -> Result<(), WorkflowError> {
        let operation = Operation::start("update_execution_status");
        let update = self.status_update(ctx, execution_id, &status, None)?;

        match Self::require_execution_item(update, expected_version).send().await {
            Ok(_) => {
                operation.finish("success");
                Ok(())
            }
            Err(e) if Self::condition_failed(&e) => {
                if tracing::enabled!(tracing::Level::DEBUG) {
                    debug!(
                        execution_id = %execution_id,
                        expected_version = ?expected_version,
                        "Execution status condition not met"
                    );
                }
                let conflict = format!(
                    "Execution {} version mismatch or already finished (expected version: {:?})",
                    execution_id, expected_version
                );
                let error = self.explain_failed_condition(ctx, execution_id, conflict).await;
                operation.finish("concurrent_update");
                Err(error)
            }
            Err(e) => {
                error!(error = %e, execution_id = %execution_id, "Failed to update execution status");
                operation.failed();
                Err(WorkflowError::Storage(format!(
                    "DynamoDB update_item failed: {}",
                    e
                )))
            }
        }
    }

    async fn update_execution_output_with_version(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        output: Value,
        expected_version: Option<u64>,
    ) -> Result<(), WorkflowError> {
        let operation = Operation::start("update_execution_output");
        let pk = Self::composite_key(ctx, execution_id)?;

        check_json_value(&output)?;
        let output_json = serde_json::to_string(&output)
            .map_err(|e| WorkflowError::Serialization(e.to_string()))?;

        let update = self
            .client
            .update_item()
            .table_name(self.executions_table())
            .key("pk", AttributeValue::S(pk))
            .key("sk", AttributeValue::S(EXECUTION_SORT_KEY.to_string()))
            .update_expression(
                "SET output_json = :output, version = version + :one, updated_at = :now",
            )
            .expression_attribute_values(":output", AttributeValue::S(output_json))
            .expression_attribute_values(":one", AttributeValue::N("1".to_string()))
            .expression_attribute_values(
                ":now",
                AttributeValue::N(Utc::now().timestamp().to_string()),
            );

        match Self::require_execution_item(update, expected_version).send().await {
            Ok(_) => {
                operation.finish("success");
                Ok(())
            }
            Err(e) if Self::condition_failed(&e) => {
                let conflict = format!(
                    "Execution {} version mismatch or already finished (concurrent update detected)",
                    execution_id
                );
                Err(self.explain_failed_condition(ctx, execution_id, conflict).await)
            }
            Err(e) => {
                error!(error = %e, execution_id = %execution_id, "Failed to update execution output");
                operation.failed();
                Err(WorkflowError::Storage(format!(
                    "DynamoDB update_item failed: {}",
                    e
                )))
            }
        }
    }

    async fn update_heartbeat(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        node_id: &str,
    ) -> Result<(), WorkflowError> {
        let operation = Operation::start("update_heartbeat");
        let update = self.heartbeat_update(ctx, execution_id, node_id)?;
        let reset = self.backoff_reset_update(ctx, execution_id, node_id)?;

        match update.send().await {
            Ok(_) => {
                Self::reset_backoff_after_beat(reset, execution_id).await;
                operation.finish("success");
                Ok(())
            }
            Err(e) if Self::condition_failed(&e) => {
                // A missing or foreign execution fails the same condition; report it as NotFound
                self.get_execution(ctx, execution_id).await?;
                warn!(
                    execution_id = %execution_id,
                    node_id = %node_id,
                    "Heartbeat rejected: execution is owned by a different node"
                );
                Err(WorkflowError::ConcurrentUpdate(format!(
                    "Execution {} is not owned by node {}",
                    execution_id, node_id
                )))
            }
            Err(e) => {
                let error_code = e.code().unwrap_or("unknown").to_string();
                let error_message = e.message().map_or_else(|| e.to_string(), str::to_string);
                error!(
                    error = %e,
                    execution_id = %execution_id,
                    error_code = %error_code,
                    "Failed to update heartbeat"
                );
                operation.failed();
                Err(WorkflowError::Storage(format!(
                    "DynamoDB update_item failed: {} (code: {})",
                    error_message, error_code
                )))
            }
        }
    }

    async fn create_step_execution_with_attempt(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        step_id: &str,
        input: Value,
        attempt: u32,
    ) -> Result<String, WorkflowError> {
        let operation = Operation::start("create_step_execution");
        // The execution id inside the step id lets get/complete derive the item key
        let step_execution_id =
            format!("{}{}{}", execution_id, STEP_ID_SEPARATOR, self.ids.next());

        check_json_value(&input)?;
        let input_json = serde_json::to_string(&input)
            .map_err(|e| WorkflowError::Serialization(e.to_string()))?;
        let item =
            Self::step_item(ctx, execution_id, &step_execution_id, step_id, input_json, attempt)?;

        self.write_step(ctx, execution_id, step_id, item, operation)
            .await?;
        Ok(step_execution_id)
    }

    async fn get_step_execution(
        &self,
        ctx: &RequestContext,
        step_exec_id: &str,
    ) -> Result<StepExecution, WorkflowError> {
        let operation = Operation::start("get_step_execution");
        let not_found =
            || WorkflowError::NotFound(format!("Step execution {} not found", step_exec_id));

        // The scope is checked before the id, so an unusable scope is `PermissionDenied`
        // whatever the id looks like (the SQL backend does the same).
        require_scope(ctx)?;
        // The step item key is derived from the id: the pk is the tenant-scoped execution id
        // embedded in it, so a foreign or malformed id simply addresses no item.
        let execution_id = Self::execution_id_of_step(step_exec_id).ok_or_else(not_found)?;
        let pk = Self::composite_key(ctx, execution_id)?;

        let sk = format!("STEP#{}", step_exec_id);
        match self.get_item(self.step_executions_table(), pk, &sk).await {
            Ok(Some(item)) => {
                operation.finish("found");
                Self::item_to_step_execution(&item)
            }
            Ok(None) => {
                operation.finish("not_found");
                Err(not_found())
            }
            Err(e) => {
                operation.failed();
                Err(e)
            }
        }
    }

    async fn complete_step_execution(
        &self,
        ctx: &RequestContext,
        step_exec_id: &str,
        status: StepStatus,
        output: Option<Value>,
        error: Option<String>,
    ) -> Result<(), WorkflowError> {
        let operation = Operation::start("complete_step_execution");

        // The scope first (see `get_step_execution`); the key is derived from the id, and a
        // foreign or malformed id addresses no item
        require_scope(ctx)?;
        let not_found =
            || WorkflowError::NotFound(format!("Step execution {} not found", step_exec_id));
        let execution_id = Self::execution_id_of_step(step_exec_id).ok_or_else(not_found)?;
        let pk = Self::composite_key(ctx, execution_id)?;
        let has_error = error.is_some();
        let (expression, values) = Self::step_completion(status, output, error)?;

        let mut update = self
            .client
            .update_item()
            .table_name(self.step_executions_table())
            .key("pk", AttributeValue::S(pk))
            .key("sk", AttributeValue::S(format!("STEP#{}", step_exec_id)))
            .update_expression(expression)
            .expression_attribute_names("#status", "status")
            // update_item would otherwise create a phantom row for a missing step; the step
            // must still be RUNNING (compare-and-set, the same rule
            // as the SQL backend): a step that was closed meanwhile is `ConcurrentUpdate`
            .condition_expression("attribute_exists(pk) AND #status = :running")
            .expression_attribute_values(":running", AttributeValue::S("RUNNING".to_string()));
        if has_error {
            update = update.expression_attribute_names("#error", "error");
        }
        for (name, value) in values {
            update = update.expression_attribute_values(name, value);
        }
        match update.send().await {
            Ok(_) => {
                operation.finish("success");
                Ok(())
            }
            Err(e) if Self::condition_failed(&e) => {
                // Missing and no-longer-RUNNING fail the same condition
                self.get_step_execution(ctx, step_exec_id).await?;
                operation.finish("concurrent_update");
                Err(WorkflowError::ConcurrentUpdate(format!(
                    "Step execution {} is no longer RUNNING; it was closed by another writer",
                    step_exec_id
                )))
            }
            Err(e) => {
                error!(error = %e, step_exec_id = %step_exec_id, "Failed to complete step execution");
                operation.failed();
                Err(WorkflowError::Storage(format!(
                    "DynamoDB update_item failed: {}",
                    e
                )))
            }
        }
    }

    /// One page of the step history: a strongly consistent `Query` on the execution's partition,
    /// `begins_with(sk, "STEP#")` for the first page and `sk > :after` after a token (a range
    /// condition, not an `ExclusiveStartKey`), with `Limit`. The order is the sort
    /// key, `STEP#{step execution id}`, and the id is `{execution id}:{ULID}`. Decision: the
    /// order is the ULID order, not (`started_at`, id). Sorting by start time
    /// would need the whole partition read and sorted in memory, which is what paging removes;
    /// the ULIDs of one storage instance increase with creation, so the two orders agree for
    /// steps written by one instance, and differ only for steps of instances whose clocks are
    /// more than a second apart. The token's key is `[tenant, namespace, step execution id]`.
    async fn get_step_execution_history(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        page: PageRequest,
    ) -> Result<Page<StepExecution>, WorkflowError> {
        let operation = Operation::start("get_step_execution_history");
        let (tenant_id, namespace) = require_scope(ctx)?;
        let (limit, after) = page.resolve()?;
        let after = after.map(|key| scoped_fields(ctx, &key, 1)).transpose()?;
        // The token must name a step of THIS execution (`{execution id}:{ULID}`); anything else
        // would be a range condition on another execution's key space
        if let Some(fields) = &after {
            require_token_part("id", &fields[0])?;
            if Self::execution_id_of_step(&fields[0]) != Some(execution_id) {
                return Err(malformed_token());
            }
        }
        // Step rows are keyed by the tenant-scoped execution id; resolving the
        // execution first makes a missing or foreign one NotFound, not an empty history.
        self.get_execution(ctx, execution_id).await?;

        let start = after.as_ref().map(|fields| fields[0].as_str());
        let items = self
            .step_items(ctx, execution_id, start, overfetch_limit(limit))
            .await?
            .items;
        let page = Page::from_overfetch(items, limit, |item| {
            encode_key(&[tenant_id, namespace, Self::string_attr(item, "step_execution_id")])
        });
        // A row that cannot be read FAILS the read, naming the row (as on SQL):
        // a resume replays this history, and a skipped COMPLETED row
        // would make it run that step again. With paging the page that holds it fails.
        let items = page
            .items
            .iter()
            .map(|item| {
                Self::item_to_step_execution(item).map_err(|error| {
                    let id = Self::string_attr(item, "step_execution_id");
                    unreadable_row("step_execution", id, &error)
                })
            })
            .collect::<Result<Vec<_>, _>>();
        match items {
            Ok(items) => {
                operation.finish("success");
                Ok(Page { items, next: page.next })
            }
            Err(error) => {
                operation.failed();
                Err(error)
            }
        }
    }

    async fn send_signal(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        signal_name: &str,
        payload: Value,
    ) -> Result<(), WorkflowError> {
        let operation = Operation::start("send_signal");
        let signal_id = self.ids.next();
        let received_at = Utc::now().timestamp();
        // The id keeps signals received in the same second apart; it is a monotonic ULID, so
        // within one storage instance they sort in arrival order, like the SQL backend
        let sk = format!("{}{}#{}", Self::signal_sk_prefix(signal_name), received_at, signal_id);

        check_json_value(&payload)?;
        let payload_json = serde_json::to_string(&payload)
            .map_err(|e| WorkflowError::Serialization(e.to_string()))?;

        let item = HashMap::from([
            ("pk".to_string(), AttributeValue::S(Self::composite_key(ctx, execution_id)?)),
            ("sk".to_string(), AttributeValue::S(sk)),
            ("signal_id".to_string(), AttributeValue::S(signal_id)),
            ("execution_id".to_string(), AttributeValue::S(execution_id.to_string())),
            ("signal_name".to_string(), AttributeValue::S(signal_name.to_string())),
            ("payload".to_string(), AttributeValue::S(payload_json)),
            ("received_at".to_string(), AttributeValue::N(received_at.to_string())),
        ]);

        // Verify the tenant-scoped execution exists and write the signal in one
        // transaction, so a missing or foreign execution never receives a signal.
        let parent = (Self::composite_key(ctx, execution_id)?, EXECUTION_SORT_KEY.to_string());
        let written = self
            .put_if_exists(self.executions_table(), parent, &self.signals_table(), item)
            .await;
        match written {
            Ok(true) => {
                operation.finish("success");
                Ok(())
            }
            Ok(false) => Err(WorkflowError::NotFound(format!(
                "Execution {} not found",
                execution_id
            ))),
            Err(e) => {
                error!(error = %e, execution_id = %execution_id, signal_name = %signal_name, "Failed to send signal");
                operation.failed();
                Err(e)
            }
        }
    }

    async fn check_signal(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        signal_name: &str,
    ) -> Result<Option<Value>, WorkflowError> {
        let operation = Operation::start("check_signal");
        // Signal rows are keyed by the tenant-scoped execution id; resolving the
        // execution first makes a missing or foreign one NotFound, not "no signal".
        self.get_execution(ctx, execution_id).await?;

        // A stored payload that is not valid JSON is consumed and skipped, like an
        // unreadable item in a list, so it cannot block the signals behind it
        let mut payload = None;
        while let Some((signal_id, payload_json)) = self
            .take_oldest_signal(ctx, execution_id, signal_name)
            .await?
        {
            let parsed = serde_json::from_str(&payload_json).map_err(|e| {
                WorkflowError::Serialization(format!("Invalid JSON in signal payload: {}", e))
            });
            payload = skip_unreadable("signal", &signal_id, parsed);
            if payload.is_some() {
                break;
            }
        }

        operation.finish(if payload.is_some() { "found" } else { "not_found" });
        Ok(payload)
    }

    /// One page of the executions of the scope, in (creation time, execution id) order, the SQL
    /// order. Without a `node_id` each status is one query of the status index (partition
    /// `status_scope`); with a `node_id` the owner's executions come from the node index
    /// (partition `node_owner`) and the statuses are a filter. Both indexes are sorted by the
    /// immutable `created_key`, so the streams of several statuses merge into ONE order
    /// ([`merge`]) and the token is ONE position, `[tenant, namespace, creation time, execution
    /// id]`, the same shape as SQL's. The definition id is a filter inside the same query.
    ///
    /// The continuation is a range condition on `created_key`, never an `ExclusiveStartKey`, so
    /// an execution that changed status or owner between pages cannot invalidate the cursor and
    /// an item is never returned twice. A query cut short by [`MAX_QUERY_ROUNDS`] gives a short
    /// page WITH a cursor (the position DynamoDB reached).
    async fn list_executions_by_status(
        &self,
        ctx: &RequestContext,
        statuses: Vec<ExecutionStatus>,
        node_id: Option<&str>,
        definition_id: Option<&str>,
        page: PageRequest,
    ) -> Result<Page<WorkflowExecution>, WorkflowError> {
        let operation = Operation::start("list_executions_by_status");
        let (tenant_id, namespace) = require_scope(ctx)?;
        let (limit, after) = page.resolve()?;
        let after = after
            .map(|key| -> Result<String, WorkflowError> {
                let fields = scoped_fields(ctx, &key, 2)?;
                let created_at = fields[0].parse::<i64>().ok().filter(|time| *time >= 0);
                let created_at = created_at.filter(|_| !fields[1].is_empty()).ok_or_else(malformed_token)?;
                require_token_part("id", &fields[1])?;
                Ok(created_key(created_at, &fields[1]))
            })
            .transpose()?;
        // The filters are values the storage could hold, refused like on every other call
        node_id.map(require_node_id).transpose()?;
        definition_id.map(|id| require_definition_part("id", id)).transpose()?;

        // A status listed twice is read once, like the SQL `IN` list; none is an empty page
        let mut statuses = statuses;
        statuses.sort_by_key(|status| status.as_sql_str());
        statuses.dedup();
        if statuses.is_empty() {
            operation.finish("success");
            return Ok(Page { items: Vec::new(), next: None });
        }

        let streams = self
            .execution_streams(
                ctx,
                &statuses,
                (node_id, definition_id),
                after.as_deref(),
                overfetch_limit(limit),
            )
            .await?;
        let merged = merge(streams, limit);
        let next = merged
            .position
            .as_deref()
            .and_then(created_key_parts)
            .map(|(created_at, id)| encode_token(&encode_key(&[tenant_id, namespace, &created_at.to_string(), id])));
        let items = merged
            .emitted
            .into_iter()
            .filter_map(|(_, item)| {
                let id = Self::string_attr(&item, "execution_id").to_string();
                skip_unreadable("execution", &id, Self::item_to_execution(&item))
            })
            .collect();

        operation.finish("success");
        Ok(Page { items, next })
    }

    /// One page of the stale scan, in the merged (heartbeat, tenant, namespace, execution id)
    /// order. The recovery index is read as one query per shard of each in-flight status; the
    /// streams are merged by [`merge`]. The token holds one cursor per shard that is not
    /// finished (see [`Self::recovery_page`] and [`Self::stale_cursors`]): keys DynamoDB
    /// itself returned. The confirming strongly consistent read
    /// covers the page only, and drops entries that are no longer stale, so a page can hold
    /// fewer than `limit` items while `next` is present; a heartbeat between two pages moves
    /// the entry in the index (documented on the trait).
    async fn list_stale_executions(
        &self,
        _scope: &RecoveryScope,
        only_scope: Option<(&str, &str)>,
        stale_threshold_seconds: u64,
        statuses: Vec<ExecutionStatus>,
        page: PageRequest,
    ) -> Result<Page<(RequestContext, WorkflowExecution)>, WorkflowError> {
        let only_scope = require_filter_scope(only_scope)?;
        let (limit, after) = page.resolve_up_to(MAX_STALE_TOKEN_LEN)?;

        // Only in-flight executions are in the index, and only they can be stale
        let mut wanted: Vec<_> = statuses.into_iter().filter(is_in_flight).collect();
        wanted.sort_by_key(|status| status.as_sql_str());
        wanted.dedup();

        let cursors = after
            .map(|key| Self::stale_cursors(&key, only_scope, &wanted))
            .transpose()?;
        let operation = Operation::start("list_stale_executions");
        let threshold = i64::try_from(stale_threshold_seconds).unwrap_or(i64::MAX);
        let now = Utc::now().timestamp();
        let times = (now, now.saturating_sub(threshold));

        let (candidates, next) = self
            .recovery_page(&wanted, times, only_scope, cursors, limit)
            .await?;
        let stale = self.confirmed_stale(&candidates, &wanted, times).await?;

        operation.finish("success");
        Ok(Page { items: stale, next: next.map(|cursors| encode_token(&Self::stale_token_key(&cursors))) })
    }

    async fn claim_stale_execution(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        new_node_id: &str,
        stale_threshold_seconds: u64,
        decision: ClaimDecision<'_>,
    ) -> Result<u32, WorkflowError> {
        require_claim_decision(&decision)?;
        let now_secs = Utc::now().timestamp();
        let threshold = i64::try_from(stale_threshold_seconds).unwrap_or(i64::MAX);
        let cutoff = now_secs.saturating_sub(threshold);
        let (update, expected_attempts) = match decision {
            ClaimDecision::Resume { expected_attempts, retry_delay_secs } => {
                // Bounded by `MAX_RETRY_DELAY_SECS`, checked above
                let not_before = now_secs.saturating_add(i64::try_from(retry_delay_secs).unwrap_or(0));
                let update = self
                    .resume_update(ctx, execution_id, new_node_id, not_before)?
                    .expression_attribute_values(
                        ":next_attempts",
                        AttributeValue::N(expected_attempts.saturating_add(1).to_string()),
                    );
                (update, expected_attempts)
            }
            ClaimDecision::Exhausted { expected_attempts, reason } => {
                let failed = ExecutionStatus::ExecutionStatusFailed;
                let update = self.status_update(ctx, execution_id, &failed, Some(reason))?;
                (update, expected_attempts)
            }
        };
        let status_value = |status: ExecutionStatus| AttributeValue::S(status.as_sql_str().to_string());
        let result = update
            .condition_expression(CLAIM_CONDITION)
            .expression_attribute_names("#status", "status")
            .expression_attribute_values(":now", AttributeValue::N(now_secs.to_string()))
            .expression_attribute_values(":cutoff", AttributeValue::N(cutoff.to_string()))
            .expression_attribute_values(":running", status_value(ExecutionStatus::ExecutionStatusRunning))
            .expression_attribute_values(":pending", status_value(ExecutionStatus::ExecutionStatusPending))
            .expression_attribute_values(":expected", AttributeValue::N(expected_attempts.to_string()))
            .send()
            .await;

        match result {
            Ok(_) => Ok(match decision {
                ClaimDecision::Resume { .. } => expected_attempts.saturating_add(1),
                ClaimDecision::Exhausted { .. } => expected_attempts,
            }),
            Err(e) if Self::condition_failed(&e) => {
                // A missing or foreign execution fails the same condition; report it as NotFound
                self.get_execution(ctx, execution_id).await?;
                Err(WorkflowError::ConcurrentUpdate(format!(
                    "Execution {} is no longer stale, is backed off or was claimed first",
                    execution_id
                )))
            }
            Err(e) => {
                error!(error = %e, execution_id = %execution_id, "Failed to claim execution");
                Err(WorkflowError::Storage(format!(
                    "DynamoDB update_item failed: {}",
                    e
                )))
            }
        }
    }

    /// Releases the RUNNING executions `node_id` owns in the caller's scope (see
    /// [`WorkflowStorage::release_ownership`]).
    ///
    /// The owned executions come from the eventually consistent `node_index`, so one written
    /// moments ago may be missed; the stale scan recovers it once its heartbeat is old enough.
    /// Each execution is then released by its own conditional write (still RUNNING and still
    /// owned by `node_id`), so an execution that finished or changed hands in between is left
    /// alone and not counted. The writes are sequential: a node owns few executions at
    /// shutdown, and each write is independent.
    async fn release_ownership(
        &self,
        ctx: &RequestContext,
        node_id: &str,
    ) -> Result<u64, WorkflowError> {
        let operation = Operation::start("release_ownership");
        require_scope(ctx)?;

        // The owned executions are read and released a bounded page at a time. The next page
        // continues at the LastEvaluatedKey DynamoDB returned (never
        // a key built by this code), so every execution of the node's partition is read once.
        let mut released = 0;
        let mut resume = None;
        loop {
            let read = self.running_of_node(ctx, node_id, resume.take()).await?;
            resume = read.resume;
            for item in &read.items {
                let execution_id = Self::string_attr(item, "execution_id");
                match self.release_item(ctx, execution_id, node_id).await {
                    Ok(true) => released += 1,
                    Ok(false) => {}
                    Err(e) => {
                        operation.failed();
                        return Err(e);
                    }
                }
            }
            if resume.is_none() {
                break;
            }
        }

        operation.finish("success");
        Ok(released)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(tenant: &str, namespace: &str) -> RequestContext {
        RequestContext::new_without_auth(tenant.to_string(), namespace.to_string())
    }

    #[test]
    fn keys_of_distinct_scopes_never_share_a_prefix() {
        let key = DynamoDBWorkflowStorage::composite_key(&ctx("a", "b"), "exec").unwrap();
        assert_eq!(key, "a#b#exec");
        let tenant_namespace = DynamoDBWorkflowStorage::tenant_namespace_key(&ctx("a", "b"));
        assert_eq!(tenant_namespace.unwrap(), "a#b");
    }

    #[test]
    fn scopes_with_the_delimiter_or_empty_parts_are_refused() {
        for scope in [
            ctx("a", "b#c"),
            ctx("a#b", "c"),
            ctx("#", "c"),
            ctx("", "ns"),
            ctx("tenant", ""),
            RequestContext::system_admin(),
        ] {
            assert!(matches!(
                DynamoDBWorkflowStorage::composite_key(&scope, "exec"),
                Err(WorkflowError::PermissionDenied)
            ));
            assert!(matches!(
                DynamoDBWorkflowStorage::tenant_namespace_key(&scope),
                Err(WorkflowError::PermissionDenied)
            ));
        }
    }

    #[test]
    fn step_ids_carry_the_execution_they_belong_to() {
        assert_eq!(
            DynamoDBWorkflowStorage::execution_id_of_step("01EXEC:01STEP"),
            Some("01EXEC")
        );
        assert_eq!(DynamoDBWorkflowStorage::execution_id_of_step("no-separator"), None);
        assert_eq!(DynamoDBWorkflowStorage::execution_id_of_step(":01STEP"), None);
    }

    #[test]
    fn signal_names_are_escaped_in_sort_keys() {
        let plain = DynamoDBWorkflowStorage::signal_sk_prefix("approval");
        assert_eq!(plain, "SIGNAL#approval#");
        let with_delimiter = DynamoDBWorkflowStorage::signal_sk_prefix("a#b");
        assert_eq!(with_delimiter, "SIGNAL#a%23b#");
        // The prefix of "a" is not a prefix of the keys of "a#b"
        let a_prefix = DynamoDBWorkflowStorage::signal_sk_prefix("a");
        assert!(!format!("{with_delimiter}1700000000#id").starts_with(&a_prefix));
        // Escaping keeps "a%23b" and "a#b" apart
        let literal_percent = DynamoDBWorkflowStorage::signal_sk_prefix("a%23b");
        assert_ne!(literal_percent, with_delimiter);
    }

    #[test]
    fn items_without_a_heartbeat_have_none_and_with_one_expose_it() {
        let mut item: HashMap<String, AttributeValue> = [
            ("execution_id", "e1"),
            ("definition_id", "wf"),
            ("definition_version", "1.0"),
            ("status", "RUNNING"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), AttributeValue::S(v.to_string())))
        .collect();
        let without = DynamoDBWorkflowStorage::item_to_execution(&item).unwrap();
        assert!(without.last_heartbeat.is_none());

        item.insert("last_heartbeat".to_string(), AttributeValue::N("1700000000".to_string()));
        let with = DynamoDBWorkflowStorage::item_to_execution(&item).unwrap();
        assert_eq!(with.last_heartbeat.unwrap().seconds, 1_700_000_000);
    }

    #[test]
    fn status_updates_set_the_timestamps_their_status_implies() {
        let expression =
            |status: &ExecutionStatus| DynamoDBWorkflowStorage::status_update_expression(status, false);
        let pending = expression(&ExecutionStatus::ExecutionStatusPending);
        assert!(!pending.contains("completed_at") && !pending.contains("last_heartbeat"));
        let running = expression(&ExecutionStatus::ExecutionStatusRunning);
        assert!(running.contains("last_heartbeat = :now") && running.contains("if_not_exists(started_at"));
        for finished in [
            ExecutionStatus::ExecutionStatusCompleted,
            ExecutionStatus::ExecutionStatusFailed,
            ExecutionStatus::ExecutionStatusCancelled,
            ExecutionStatus::ExecutionStatusTimedOut,
        ] {
            assert!(expression(&finished).contains("completed_at = :now"));
        }
        // The partition key of the status index is always rewritten with the status; its sort
        // key (the creation time) never is
        assert!(pending.contains("status_scope = :status_scope"));
        assert!(!pending.contains("created_key"));
        // The node index holds in-flight executions only: a final status removes the owner key
        assert!(!pending.contains("node_owner") && !running.contains("node_owner"));
        assert!(expression(&ExecutionStatus::ExecutionStatusCompleted).contains("node_owner"));
    }

    #[test]
    fn an_exhaustion_stores_its_reason_leaves_both_indexes_and_clears_the_owner() {
        let failed = ExecutionStatus::ExecutionStatusFailed;
        let with_reason = DynamoDBWorkflowStorage::status_update_expression(&failed, true);
        // `error` is a reserved word: it is only ever written through the `#error` name
        assert!(with_reason.contains(", #error = :error"), "{with_reason}");
        assert!(!with_reason.contains(", error"), "{with_reason}");
        assert!(
            with_reason.ends_with(" REMOVE recovery_shard, node_owner, node_id"),
            "{with_reason}"
        );
        let without = DynamoDBWorkflowStorage::status_update_expression(&failed, false);
        assert!(!without.contains("error") && !without.contains("node_id"), "{without}");
    }

    #[test]
    fn a_step_completion_names_the_reserved_word_error_only_when_it_has_one() {
        let (with, values) = DynamoDBWorkflowStorage::step_completion(
            StepStatus::StepStatusFailed,
            None,
            Some("boom".into()),
        )
        .unwrap();
        assert!(with.ends_with(", #error = :error"), "{with}");
        assert!(values.contains_key(":error"));
        let (without, values) =
            DynamoDBWorkflowStorage::step_completion(StepStatus::StepStatusFailed, None, None).unwrap();
        assert!(!without.contains("error"), "{without}");
        assert!(!values.contains_key(":error"));
    }

    #[test]
    fn the_claim_condition_checks_staleness_the_backoff_and_the_expected_count() {
        for part in [
            "last_heartbeat < :cutoff",
            "attribute_not_exists(not_before) OR not_before <= :now",
            "resume_attempts = :expected",
            "#status IN (:running, :pending)",
        ] {
            assert!(CLAIM_CONDITION.contains(part), "{part}");
        }
        // The resume update counts the attempt and sets the backoff in the same write
        assert!(CLAIM_UPDATE.contains("resume_attempts = :next_attempts"));
        assert!(CLAIM_UPDATE.contains("not_before = :not_before"));
        // The recovery index carries `not_before` for the scan's filter
        assert_eq!(RECOVERY_INDEX_SPEC.included, ["not_before"]);
    }

    #[test]
    fn index_keys_sort_by_creation_time_then_id_and_round_trip() {
        // Padding makes byte order numeric order
        assert!(created_key(9, "z") < created_key(10, "a"));
        assert!(created_key(10, "a") < created_key(10, "b"));
        assert_eq!(created_key_parts(&created_key(1_700_000_000, "01E")), Some((1_700_000_000, "01E")));
        for bad in ["", "x#id", "-1#id", "12", "-000000000000000001#id"] {
            assert_eq!(created_key_parts(bad), None, "{bad}");
        }
        let scope = ctx("t", "ns");
        let running = ExecutionStatus::ExecutionStatusRunning;
        assert_eq!(DynamoDBWorkflowStorage::status_scope(&scope, &running).unwrap(), "t#ns#RUNNING");
        assert_eq!(DynamoDBWorkflowStorage::node_owner(&scope, "n#1").unwrap(), "t#ns#n#1");
        assert!(DynamoDBWorkflowStorage::node_owner(&ctx("", "ns"), "n").is_err());
    }

    fn stale_token(groups: &[[&str; STALE_CURSOR_FIELDS]]) -> Vec<u8> {
        let fields: Vec<&str> = groups.iter().flatten().copied().collect();
        encode_key(&fields)
    }

    fn in_flight() -> Vec<ExecutionStatus> {
        vec![ExecutionStatus::ExecutionStatusPending, ExecutionStatus::ExecutionStatusRunning]
    }

    #[test]
    fn stale_cursors_round_trip_and_must_fit_the_query() {
        let id = "01EXEC0001";
        let shard = DynamoDBWorkflowStorage::recovery_shard(&ExecutionStatus::ExecutionStatusRunning, id).unwrap();
        let token = stale_token(&[
            [shard.as_str(), "1700", "t", "ns", id],
            ["PENDING#3", "", "", "", ""],
        ]);
        let cursors = DynamoDBWorkflowStorage::stale_cursors(&token, Some(("t", "ns")), &in_flight()).unwrap();
        assert_eq!(cursors.len(), 2);
        assert_eq!(cursors[0].after.as_ref().unwrap().heartbeat, 1700);
        assert_eq!(cursors[1].after, None);
        assert_eq!(DynamoDBWorkflowStorage::stale_token_key(&cursors), token);

        let malformed = |token: Vec<u8>, scope: Option<(&str, &str)>, wanted: &[ExecutionStatus]| {
            let error = DynamoDBWorkflowStorage::stale_cursors(&token, scope, wanted).unwrap_err();
            assert!(matches!(&error, WorkflowError::InvalidDefinition(m) if m.contains("malformed")), "{error:?}");
        };
        // a shard of a status that is not wanted, or that does not exist
        malformed(stale_token(&[["COMPLETED#1", "", "", "", ""]]), None, &in_flight());
        malformed(stale_token(&[["RUNNING#99", "", "", "", ""]]), None, &in_flight());
        malformed(stale_token(&[["PENDING#1", "", "", "", ""]]), None, &[ExecutionStatus::ExecutionStatusRunning]);
        // the same shard twice
        malformed(stale_token(&[["PENDING#1", "", "", "", ""], ["PENDING#1", "", "", "", ""]]), None, &in_flight());
        // a heartbeat that is no number, a key that hashes to another shard, an unusable scope
        malformed(stale_token(&[[shard.as_str(), "x", "t", "ns", id]]), None, &in_flight());
        let other_shard = if shard == "RUNNING#0" { "RUNNING#1" } else { "RUNNING#0" };
        malformed(stale_token(&[[other_shard, "5", "t", "ns", id]]), None, &in_flight());
        malformed(stale_token(&[[shard.as_str(), "5", "t#x", "ns", id]]), None, &in_flight());
        malformed(stale_token(&[[shard.as_str(), "5", "", "ns", id]]), None, &in_flight());
        // a field count that is no multiple of the cursor size
        malformed(encode_key(&["RUNNING#1", "5"]), None, &in_flight());
        // another tenant with only_scope is the shared scope error, not a malformed token
        let error = DynamoDBWorkflowStorage::stale_cursors(
            &stale_token(&[[shard.as_str(), "5", "other", "ns", id]]),
            Some(("t", "ns")),
            &in_flight(),
        )
        .unwrap_err();
        assert!(matches!(&error, WorkflowError::InvalidDefinition(m) if m.contains("another tenant")));
    }

    #[test]
    fn next_cursors_follow_what_each_shard_gave_the_page() {
        let key = |heartbeat| StaleKey {
            heartbeat,
            tenant: "t".into(),
            namespace: "ns".into(),
            execution_id: format!("e{heartbeat}"),
        };
        let cursor = |shard: &str, after: Option<StaleKey>| StaleCursor { shard: shard.into(), after };
        let outcome = |last_emitted: Option<StaleKey>, left, horizon: Option<StaleKey>| StreamOutcome {
            last_emitted,
            left,
            horizon,
        };
        let cursors = [
            cursor("a", None),
            cursor("b", Some(key(1))),
            cursor("c", Some(key(2))),
            cursor("d", None),
            cursor("e", None),
        ];
        let streams = [
            outcome(Some(key(5)), 2, None),       // took some, more left: after the last taken
            outcome(None, 3, None),               // took none, items left: unchanged
            outcome(None, 0, Some(key(9))),       // cut short, nothing to give: where the read reached
            outcome(Some(key(7)), 0, None),       // took the last it had: finished
            outcome(Some(key(8)), 0, Some(key(9))), // took all but was cut short: after the last taken
        ];
        let next = next_stale_cursors(&cursors, &streams);
        let summary: Vec<(&str, Option<i64>)> =
            next.iter().map(|c| (c.shard.as_str(), c.after.as_ref().map(|k| k.heartbeat))).collect();
        assert_eq!(summary, [("a", Some(5)), ("b", Some(1)), ("c", Some(9)), ("e", Some(8))]);
    }

    #[test]
    fn stale_keys_order_like_the_sql_scan_and_rebuild_the_table_key() {
        let key = |heartbeat, tenant: &str, id: &str| StaleKey {
            heartbeat,
            tenant: tenant.to_string(),
            namespace: "ns".to_string(),
            execution_id: id.to_string(),
        };
        assert!(key(1, "z", "z") < key(2, "a", "a"));
        assert!(key(2, "a", "z") < key(2, "b", "a"));
        assert!(key(2, "a", "a") < key(2, "a", "b"));
        let item: Item = [
            ("last_heartbeat", AttributeValue::N("7".into())),
            ("pk", AttributeValue::S("t#ns#01E".into())),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
        .collect();
        let parsed = StaleKey::from_item(&item).unwrap();
        assert_eq!(parsed, key(7, "t", "01E"));
        assert_eq!(parsed.pk(), "t#ns#01E");
        assert_eq!(StaleKey::from_item(&Item::new()), None);
    }

    #[test]
    fn only_in_flight_statuses_are_in_the_recovery_index() {
        let expression =
            |status: &ExecutionStatus| DynamoDBWorkflowStorage::status_update_expression(status, false);
        for in_flight in [
            ExecutionStatus::ExecutionStatusPending,
            ExecutionStatus::ExecutionStatusRunning,
        ] {
            let set = expression(&in_flight);
            assert!(set.contains("recovery_shard = :recovery_shard"), "{set}");
            assert!(!set.contains("REMOVE"), "{set}");
            let shard = DynamoDBWorkflowStorage::recovery_shard(&in_flight, "01EXEC").unwrap();
            assert!(shard.starts_with(in_flight.as_sql_str()), "{shard}");
        }
        // Every other status, whichever way an execution ends, leaves the index
        for other in [
            ExecutionStatus::ExecutionStatusCompleted,
            ExecutionStatus::ExecutionStatusFailed,
            ExecutionStatus::ExecutionStatusCancelled,
            ExecutionStatus::ExecutionStatusTimedOut,
            ExecutionStatus::ExecutionStatusUnspecified,
        ] {
            let removed = expression(&other);
            // A final status also takes the execution out of the node index (sparse, in-flight
            // executions of a node only); the unspecified status is not final and keeps its owner
            let expected = if is_final(&other) {
                " REMOVE recovery_shard, node_owner"
            } else {
                " REMOVE recovery_shard"
            };
            assert!(removed.ends_with(expected), "{removed}");
            assert!(!removed.contains(":recovery_shard"), "{removed}");
            assert_eq!(DynamoDBWorkflowStorage::recovery_shard(&other, "01EXEC"), None);
        }
    }

    #[test]
    fn recovery_shards_are_stable_bounded_and_spread() {
        let ids: Vec<String> = (0..200).map(|n| format!("01EXEC{n:04}")).collect();
        let running = ExecutionStatus::ExecutionStatusRunning;
        let shards: std::collections::HashSet<String> = ids
            .iter()
            .map(|id| DynamoDBWorkflowStorage::recovery_shard(&running, id).unwrap())
            .collect();
        // Spread over every shard, none outside 0..RECOVERY_SHARDS
        let expected: std::collections::HashSet<String> = (0..RECOVERY_SHARDS)
            .map(|shard| DynamoDBWorkflowStorage::recovery_shard_key(&running, shard))
            .collect();
        assert_eq!(shards, expected);
        // The same id always lands in the same shard, on every node
        assert_eq!(
            DynamoDBWorkflowStorage::recovery_shard(&running, &ids[7]),
            DynamoDBWorkflowStorage::recovery_shard(&running, &ids[7])
        );
    }

    #[test]
    fn a_new_execution_item_is_indexed_for_recovery_and_keeps_its_labels() {
        let labels = HashMap::from([("team".to_string(), "genomics".to_string())]);
        let item = DynamoDBWorkflowStorage::execution_item(
            &ctx("t", "ns"),
            "01EXEC",
            ("wf", "1.0"),
            "{}".to_string(),
            Some("node-1"),
            &labels,
            1_700_000_000,
        )
        .unwrap();
        assert_eq!(
            item["recovery_shard"].as_s().unwrap(),
            &DynamoDBWorkflowStorage::recovery_shard(&ExecutionStatus::ExecutionStatusPending, "01EXEC")
                .unwrap()
        );
        assert_eq!(item["last_heartbeat"].as_n().unwrap(), "1700000000");
        // The status and node indexes: partitions by status and owner, one immutable sort key
        assert_eq!(item["created_key"].as_s().unwrap(), "00000000001700000000#01EXEC");
        assert_eq!(item["status_scope"].as_s().unwrap(), "t#ns#PENDING");
        assert_eq!(item["node_owner"].as_s().unwrap(), "t#ns#node-1");
        assert!(!item.contains_key("node_heartbeat") && !item.contains_key("status_created"));
        let execution = DynamoDBWorkflowStorage::item_to_execution(&item).unwrap();
        assert_eq!(execution.labels, labels);

        let unlabelled = DynamoDBWorkflowStorage::execution_item(
            &ctx("t", "ns"),
            "01EXEC",
            ("wf", "1.0"),
            "{}".to_string(),
            None,
            &HashMap::new(),
            1_700_000_000,
        )
        .unwrap();
        assert!(!unlabelled.contains_key("labels"));
        assert!(DynamoDBWorkflowStorage::item_to_execution(&unlabelled).unwrap().labels.is_empty());
    }

    #[test]
    fn definition_keys_identify_one_version_of_one_definition_in_one_scope() {
        let scope = ctx("t", "ns");
        let (pk, sk) = DynamoDBWorkflowStorage::definition_key(&scope, "wf", "1.0").unwrap();
        assert_eq!((pk.as_str(), sk.as_str()), ("t#ns#wf", "DEF#1.0"));
        // All versions of "wf" share one partition that no other definition has
        let partition = DynamoDBWorkflowStorage::definition_partition(&scope, "wf").unwrap();
        assert_eq!(partition, pk);
        let (other_pk, _) = DynamoDBWorkflowStorage::definition_key(&scope, "wf2", "1.0").unwrap();
        assert_ne!(other_pk, partition);
        let (_, other_sk) = DynamoDBWorkflowStorage::definition_key(&scope, "wf", "2.0").unwrap();
        assert!(other_sk.starts_with(DEFINITION_SORT_PREFIX));
        assert_ne!(other_sk, sk);
    }

    #[test]
    fn definition_ids_and_versions_that_could_collide_are_refused() {
        let scope = ctx("t", "ns");
        // Without the check, id "a" version "b#c" and id "a#b" version "c" could share a key
        for (id, version) in [("a#b", "1"), ("a", "b#c"), ("", "1"), ("a", ""), ("#", "#")] {
            assert!(
                matches!(
                    DynamoDBWorkflowStorage::definition_key(&scope, id, version),
                    Err(WorkflowError::InvalidDefinition(_))
                ),
                "{id:?} {version:?}"
            );
        }
        for id in ["a#b", ""] {
            assert!(matches!(
                DynamoDBWorkflowStorage::definition_partition(&scope, id),
                Err(WorkflowError::InvalidDefinition(_))
            ));
        }
        // The scope is checked first, so a bad scope is reported as such
        assert!(matches!(
            DynamoDBWorkflowStorage::definition_key(&ctx("", "ns"), "a#b", "1"),
            Err(WorkflowError::PermissionDenied)
        ));
    }

    #[test]
    fn definition_references_are_keyed_by_scope_id_and_version() {
        let reference = |tenant: &str, id: &str, version: &str| {
            DynamoDBWorkflowStorage::definition_reference_key(&ctx(tenant, "ns"), id, version)
        };
        assert_eq!(reference("t", "wf", "1.0").unwrap(), "t#ns#wf#1.0");
        // Another tenant, id or version never shares the partition
        for other in [reference("u", "wf", "1.0"), reference("t", "wf2", "1.0"), reference("t", "wf", "2.0")] {
            assert_ne!(other.unwrap(), "t#ns#wf#1.0");
        }
        // A delimiter or an empty part could make two references the same string
        for (id, version) in [("a#b", "1"), ("a", "b#c"), ("", "1"), ("a", "")] {
            assert!(
                matches!(reference("t", id, version), Err(WorkflowError::InvalidDefinition(_))),
                "{id:?} {version:?}"
            );
        }
        assert!(matches!(reference("", "wf", "1.0"), Err(WorkflowError::PermissionDenied)));
    }

    #[test]
    fn a_new_execution_item_names_the_definition_version_it_runs() {
        let new_item = |tenant: &str, version: &str| {
            DynamoDBWorkflowStorage::execution_item(
                &ctx(tenant, "ns"),
                "01EXEC",
                ("wf", version),
                "{}".to_string(),
                None,
                &HashMap::new(),
                1_700_000_000,
            )
        };
        assert_eq!(new_item("t", "1.0").unwrap()["definition_ref"].as_s().unwrap(), "t#ns#wf#1.0");
        assert_ne!(
            new_item("u", "1.0").unwrap()["definition_ref"],
            new_item("t", "1.0").unwrap()["definition_ref"]
        );
        assert!(matches!(new_item("t", "1#0"), Err(WorkflowError::InvalidDefinition(_))));
    }

    fn item(pairs: &[(&str, AttributeValue)]) -> HashMap<String, AttributeValue> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect()
    }

    fn s(text: &str) -> AttributeValue {
        AttributeValue::S(text.to_string())
    }

    fn n(number: &str) -> AttributeValue {
        AttributeValue::N(number.to_string())
    }

    #[test]
    fn attributes_of_the_wrong_type_fail_to_convert_instead_of_defaulting() {
        let base = [
            ("execution_id", s("e1")),
            ("definition_id", s("wf")),
            ("definition_version", s("1.0")),
            ("status", s("RUNNING")),
        ];
        let with = |extra: (&str, AttributeValue)| {
            let mut pairs = base.to_vec();
            pairs.push(extra);
            item(&pairs)
        };
        for bad in [
            ("last_heartbeat", s("yesterday")),
            ("last_heartbeat", n("not-a-number")),
            ("node_id", n("7")),
            ("error", n("7")),
            ("input_json", n("7")),
            ("labels", s("not a map")),
            ("labels", AttributeValue::M(HashMap::from([("k".to_string(), n("1"))]))),
        ] {
            let converted = DynamoDBWorkflowStorage::item_to_execution(&with(bad.clone()));
            assert!(
                matches!(converted, Err(WorkflowError::Serialization(_))),
                "{}: {converted:?}",
                bad.0
            );
        }

        let step = |extra: (&str, AttributeValue)| {
            item(&[
                ("step_execution_id", s("e1:s1")),
                ("execution_id", s("e1")),
                ("step_id", s("step")),
                ("status", s("RUNNING")),
                extra,
            ])
        };
        let converted = DynamoDBWorkflowStorage::item_to_step_execution(&step(("attempt", s("two"))));
        assert!(matches!(converted, Err(WorkflowError::Serialization(_))), "{converted:?}");
        let converted = DynamoDBWorkflowStorage::item_to_step_execution(&step(("attempt", n("-1"))));
        assert!(matches!(converted, Err(WorkflowError::Serialization(_))), "{converted:?}");
        let converted = DynamoDBWorkflowStorage::item_to_step_execution(&step(("attempt", n("3"))));
        assert_eq!(converted.unwrap().attempt, 3);
    }

    #[test]
    fn stale_entries_need_a_complete_scope_and_a_heartbeat() {
        let complete = item(&[
            ("execution_id", s("e1")),
            ("definition_id", s("wf")),
            ("definition_version", s("1.0")),
            ("status", s("RUNNING")),
            ("tenant_id", s("t")),
            ("namespace", s("ns")),
            ("last_heartbeat", n("1700000000")),
        ]);
        let (seen, scope, execution) = DynamoDBWorkflowStorage::stale_entry(&complete).unwrap();
        assert_eq!((seen, scope.tenant_id(), scope.namespace()), (1_700_000_000, "t", "ns"));
        assert_eq!(execution.execution_id, "e1");

        for missing in ["tenant_id", "namespace"] {
            let mut incomplete = complete.clone();
            incomplete.remove(missing);
            assert!(
                matches!(
                    DynamoDBWorkflowStorage::stale_entry(&incomplete),
                    Err(WorkflowError::PermissionDenied)
                ),
                "{missing}"
            );
        }
        let mut no_heartbeat = complete.clone();
        no_heartbeat.remove("last_heartbeat");
        // Neither a heartbeat nor an update time: nothing to measure staleness by
        assert!(matches!(
            DynamoDBWorkflowStorage::stale_entry(&no_heartbeat),
            Err(WorkflowError::Serialization(_))
        ));
        // Without a heartbeat the last update is when it was last seen, like the SQL backend
        no_heartbeat.insert("updated_at".to_string(), n("1700000100"));
        let (seen, _, _) = DynamoDBWorkflowStorage::stale_entry(&no_heartbeat).unwrap();
        assert_eq!(seen, 1_700_000_100);
    }

    #[test]
    fn a_definition_item_without_its_payload_fails_to_convert() {
        let converted = DynamoDBWorkflowStorage::item_to_definition(&item(&[("pk", s("t#ns#wf"))]));
        assert!(matches!(converted, Err(WorkflowError::Serialization(_))), "{converted:?}");
        let corrupt = item(&[("definition_json", s("%%%not base64%%%"))]);
        assert!(matches!(
            DynamoDBWorkflowStorage::item_to_definition(&corrupt),
            Err(WorkflowError::Serialization(_))
        ));
    }

    #[test]
    fn an_item_with_an_inexact_stored_integer_fails_to_convert() {
        let item: HashMap<String, AttributeValue> = [
            ("execution_id", "e1"),
            ("definition_id", "wf"),
            ("definition_version", "1.0"),
            ("status", "RUNNING"),
            ("input_json", r#"{"n": 9223372036854775807}"#),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), AttributeValue::S(v.to_string())))
        .collect();
        assert!(matches!(
            DynamoDBWorkflowStorage::item_to_execution(&item),
            Err(WorkflowError::Serialization(_))
        ));
    }

    /// The description of an index as DynamoDB reports it.
    fn described(
        name: &str,
        keys: &[(&str, KeyType)],
        projection: ProjectionType,
    ) -> GlobalSecondaryIndexDescription {
        described_including(name, keys, projection, &[])
    }

    /// Like [`described`], with the non-key attributes of an `Include` projection.
    fn described_including(
        name: &str,
        keys: &[(&str, KeyType)],
        projection: ProjectionType,
        included: &[&str],
    ) -> GlobalSecondaryIndexDescription {
        let mut index = GlobalSecondaryIndexDescription::builder().index_name(name);
        for (attribute, key_type) in keys {
            index = index.key_schema(
                KeySchemaElement::builder()
                    .attribute_name(*attribute)
                    .key_type(key_type.clone())
                    .build()
                    .unwrap(),
            );
        }
        let projection = Projection::builder()
            .projection_type(projection)
            .set_non_key_attributes((!included.is_empty()).then(|| {
                included.iter().map(|name| name.to_string()).collect()
            }))
            .build();
        index.projection(projection).build()
    }

    fn recovery_description(
        projection: ProjectionType,
        included: &[&str],
    ) -> GlobalSecondaryIndexDescription {
        described_including(
            RECOVERY_INDEX,
            &[("recovery_shard", KeyType::Hash), ("last_heartbeat", KeyType::Range)],
            projection,
            included,
        )
    }

    #[test]
    fn an_existing_table_must_have_every_index_with_its_keys_and_projection() {
        let check = |existing: &[GlobalSecondaryIndexDescription]| {
            DynamoDBWorkflowStorage::check_indexes("t-executions", existing, &[RECOVERY_INDEX_SPEC])
        };
        check(&[recovery_description(ProjectionType::Include, &["not_before"])]).unwrap();
        // The keys-only index of an earlier build lacks `not_before`, and so does an index that
        // includes another attribute
        for wrong in [
            recovery_description(ProjectionType::KeysOnly, &[]),
            recovery_description(ProjectionType::Include, &["status"]),
        ] {
            assert!(matches!(check(&[wrong]), Err(WorkflowError::Storage(_))));
        }

        let missing = check(&[]).unwrap_err();
        assert!(matches!(&missing, WorkflowError::Storage(m) if m.contains(RECOVERY_INDEX)), "{missing:?}");
        // The index of an earlier build (keyed by status, projecting everything) is not accepted
        let old = described(
            RECOVERY_INDEX,
            &[("status", KeyType::Hash), ("last_heartbeat", KeyType::Range)],
            ProjectionType::All,
        );
        assert!(matches!(check(&[old]), Err(WorkflowError::Storage(_))));
        let wrong_projection = recovery_description(ProjectionType::All, &[]);
        assert!(matches!(check(&[wrong_projection]), Err(WorkflowError::Storage(_))));
        let no_sort_key = described(
            RECOVERY_INDEX,
            &[("recovery_shard", KeyType::Hash)],
            ProjectionType::Include,
        );
        assert!(matches!(check(&[no_sort_key]), Err(WorkflowError::Storage(_))));
    }

    #[test]
    fn the_definition_index_must_be_keyed_by_reference_and_project_keys_only() {
        let check = |existing: &[GlobalSecondaryIndexDescription]| {
            DynamoDBWorkflowStorage::check_indexes("t-executions", existing, &[DEFINITION_INDEX_SPEC])
        };
        let description = |keys: &[(&str, KeyType)], projection| described(DEFINITION_INDEX, keys, projection);
        let expected_keys = [("definition_ref", KeyType::Hash), ("pk", KeyType::Range)];
        check(&[description(&expected_keys, ProjectionType::KeysOnly)]).unwrap();

        // A table created before the index existed
        let missing = check(&[]).unwrap_err();
        assert!(matches!(&missing, WorkflowError::Storage(m) if m.contains(DEFINITION_INDEX)), "{missing:?}");
        let wrong_projection = description(&expected_keys, ProjectionType::All);
        assert!(matches!(check(&[wrong_projection]), Err(WorkflowError::Storage(_))));
        let wrong_sort_key = description(
            &[("definition_ref", KeyType::Hash), ("sk", KeyType::Range)],
            ProjectionType::KeysOnly,
        );
        assert!(matches!(check(&[wrong_sort_key]), Err(WorkflowError::Storage(_))));
        let no_sort_key = description(&[("definition_ref", KeyType::Hash)], ProjectionType::KeysOnly);
        assert!(matches!(check(&[no_sort_key]), Err(WorkflowError::Storage(_))));
    }

    #[tokio::test]
    async fn bounded_runs_never_exceed_the_limit_and_return_every_result() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let (running, highest) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let jobs: Vec<_> = (0..20)
            .map(|n| {
                let (running, highest) = (running.clone(), highest.clone());
                async move {
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    highest.fetch_max(now, Ordering::SeqCst);
                    for _ in 0..3 {
                        tokio::task::yield_now().await;
                    }
                    running.fetch_sub(1, Ordering::SeqCst);
                    Ok::<_, WorkflowError>(n)
                }
            })
            .collect();

        let mut results = run_bounded(jobs, 4).await.unwrap();
        results.sort_unstable();
        assert_eq!(results, (0..20).collect::<Vec<_>>());
        assert!(highest.load(Ordering::SeqCst) <= 4);
    }

    #[tokio::test]
    async fn a_failing_job_fails_the_bounded_run() {
        let jobs: Vec<_> = (0..5)
            .map(|n| async move {
                if n == 3 {
                    Err(WorkflowError::Storage("boom".to_string()))
                } else {
                    Ok(n)
                }
            })
            .collect();
        assert!(matches!(run_bounded(jobs, 2).await, Err(WorkflowError::Storage(_))));
    }
}
