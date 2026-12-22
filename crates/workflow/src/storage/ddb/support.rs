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

//! Key types, index specs, query builders and bounded-run helpers.

use super::*;

/// A DynamoDB item.
pub(super) type Item = HashMap<String, AttributeValue>;

/// Separates the execution id from the ULID in a step execution id.
pub(super) const STEP_ID_SEPARATOR: char = ':';

/// Prefix of the sort key of a definition version.
pub(super) const DEFINITION_SORT_PREFIX: &str = "DEF#";

/// Prefix of the sort key of a step execution.
pub(super) const STEP_SORT_PREFIX: &str = "STEP#";

/// Sort key of an execution item.
pub(super) const EXECUTION_SORT_KEY: &str = "EXEC";

/// Executions of a node that `release_ownership` reads, and then releases, per page. Decision:
/// 100, so a node that owns thousands of executions at shutdown reads them in bounded pages
/// instead of holding the whole list; the writes stay sequential.
pub(super) const RELEASE_PAGE_SIZE: usize = 100;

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
pub(super) const MAX_QUERY_ROUNDS: usize = 10;

/// The position of an entry of the recovery index in the merged stale order: (last heartbeat,
/// tenant, namespace, execution id). Derived `Ord` is the order of the SQL stale scan.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct StaleKey {
    pub(super) heartbeat: i64,
    pub(super) tenant: String,
    pub(super) namespace: String,
    pub(super) execution_id: String,
}

impl StaleKey {
    /// The position of a recovery index entry (or of a `LastEvaluatedKey` of the index):
    /// `last_heartbeat` and the table key `{tenant}#{namespace}#{execution id}`. `None` if the
    /// item has neither.
    pub(super) fn from_item(item: &Item) -> Option<Self> {
        let heartbeat =
            DynamoDBWorkflowStorage::number_attr::<i64>(item, "last_heartbeat").ok()??;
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
    pub(super) fn pk(&self) -> String {
        format!(
            "{}{KEY_DELIMITER}{}{KEY_DELIMITER}{}",
            self.tenant, self.namespace, self.execution_id
        )
    }
}

/// Where one shard query of a stale scan continues: after `after` (the key of the last entry of
/// that shard that was returned), or from the start of the shard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StaleCursor {
    /// The recovery index partition, `{status}#{shard}`.
    pub(super) shard: String,
    pub(super) after: Option<StaleKey>,
}

/// The sort key of an execution in the status and node indexes: its creation time, padded to a
/// fixed width so that byte order is numeric order, then its id. IMMUTABLE for the life of the
/// item, which is what makes a sweep over those indexes stable.
pub(super) fn created_key(created_at: i64, execution_id: &str) -> String {
    format!("{created_at:020}#{execution_id}")
}

/// The `[creation time, execution id]` of a `created_key`, in the form tokens carry them;
/// `None` for a key that is not one.
pub(super) fn created_key_parts(key: &str) -> Option<(i64, &str)> {
    let (created_at, execution_id) = key.split_once('#')?;
    Some((
        created_at.parse::<i64>().ok().filter(|time| *time >= 0)?,
        execution_id,
    ))
}

/// Definitions of one scope, keyed by `tenant_namespace` and `pk`.
pub(super) const SCOPE_INDEX: &str = "scope_index";

/// Executions of one scope by status.
pub(super) const STATUS_INDEX: &str = "status_index";

/// Executions of one scope by owning node.
pub(super) const NODE_INDEX: &str = "node_index";

/// In-flight executions of every tenant by status shard, ordered by last heartbeat.
pub(super) const RECOVERY_INDEX: &str = "recovery_index";

/// Executions of one version of a definition.
pub(super) const DEFINITION_INDEX: &str = "definition_index";

/// Partitions per status of the recovery index. The in-flight executions of one status spread
/// over this many index partitions, so that a busy cluster does not write them all to one.
pub const RECOVERY_SHARDS: u64 = 8;

/// Statuses the recovery index holds: PENDING and RUNNING (see `is_in_flight`).
pub(super) const RECOVERY_STATUSES: u64 = 2;

// A stale token holds one cursor per shard query, that is one per shard of each in-flight status;
// the token bound (`MAX_STALE_TOKEN_LEN`) is sized from `MAX_STALE_CURSORS`, so changing the
// shard count or the in-flight statuses without resizing it must not compile
const _: () = assert!(MAX_STALE_CURSORS as u64 == RECOVERY_SHARDS * RECOVERY_STATUSES);

/// Queries of the recovery index that run at once during a stale scan.
pub(super) const RECOVERY_QUERY_CONCURRENCY: usize = 4;

/// Reads of recovery candidates from the table that run at once during a stale scan.
pub(super) const CANDIDATE_READ_CONCURRENCY: usize = 16;

/// How long table creation may take before the storage gives up.
pub(super) const TABLE_ACTIVE_TIMEOUT: Duration = Duration::from_secs(60);

/// What a takeover of a stale execution changes: the owner, its heartbeat, the counted attempt
/// and the time before which the execution is not claimed again.
pub(super) const CLAIM_UPDATE: &str = "SET node_id = :node_id, version = version + :one, \
     last_heartbeat = :now, updated_at = :now, node_owner = :node_owner, \
     resume_attempts = :next_attempts, not_before = :not_before";

/// What a takeover (or an exhaustion) requires: an execution in flight whose last heartbeat, or
/// without one the last update, predates the cutoff; not backed off; with the attempt count the
/// caller read. Checked on the base table, whatever an index said.
pub(super) const CLAIM_CONDITION: &str =
    "attribute_exists(pk) AND #status IN (:running, :pending) AND \
     (last_heartbeat < :cutoff OR \
     (attribute_not_exists(last_heartbeat) AND updated_at < :cutoff)) AND \
     (attribute_not_exists(not_before) OR not_before <= :now) AND resume_attempts = :expected";

/// What a heartbeat after the backoff does: the counter and the backoff are reset. Its condition
/// holds only for the owner, with a backoff that has passed.
pub(super) const BACKOFF_RESET_UPDATE: &str = "SET resume_attempts = :zero REMOVE not_before";
pub(super) const BACKOFF_RESET_CONDITION: &str =
    "node_id = :node_id AND attribute_exists(not_before) AND not_before <= :now";

/// A global secondary index of a table: its keys and what it projects.
pub(super) struct IndexSpec {
    pub(super) name: &'static str,
    pub(super) partition_key: &'static str,
    pub(super) sort_key: &'static str,
    pub(super) projection: ProjectionType,
    /// The non-key attributes an `Include` projection carries (empty for the other kinds).
    pub(super) included: &'static [&'static str],
}

/// Definitions of one scope, ordered by `definition_order` (`{id}#{version}`), which is unique
/// per version so that the order of the versions of one id does not depend on how DynamoDB
/// orders index entries with equal keys. Projects everything: a listing reads the definitions
/// from it.
pub(super) const SCOPE_INDEX_SPEC: IndexSpec = IndexSpec {
    name: SCOPE_INDEX,
    partition_key: "tenant_namespace",
    sort_key: "definition_order",
    projection: ProjectionType::All,
    included: &[],
};

/// Executions of one scope in one status (`status_scope` =
/// `{tenant}#{namespace}#{STATUS}`, rewritten by every status write), ordered by the immutable
/// `created_key`. Projects everything: a listing reads the executions from it.
pub(super) const STATUS_INDEX_SPEC: IndexSpec = IndexSpec {
    name: STATUS_INDEX,
    partition_key: "status_scope",
    sort_key: "created_key",
    projection: ProjectionType::All,
    included: &[],
};

/// Executions of one node (`node_owner` = `{tenant}#{namespace}#{node_id}`, set by creation
/// with an owner and by a takeover, removed by a release; sparse), ordered by the immutable
/// `created_key`. Projects everything.
pub(super) const NODE_INDEX_SPEC: IndexSpec = IndexSpec {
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
pub(super) const RECOVERY_INDEX_SPEC: IndexSpec = IndexSpec {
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
pub(super) const DEFINITION_INDEX_SPEC: IndexSpec = IndexSpec {
    name: DEFINITION_INDEX,
    partition_key: "definition_ref",
    sort_key: "pk",
    projection: ProjectionType::KeysOnly,
    included: &[],
};

/// Latency and outcome metrics of one storage operation, recorded as
/// `plexspaces_workflow_ddb_{operation}_duration_seconds`, `..._total` (labelled with the
/// result) and `..._errors_total`.
pub(super) struct Operation {
    pub(super) name: &'static str,
    pub(super) started: std::time::Instant,
}

impl Operation {
    /// Starts timing the operation `name`.
    pub(super) fn start(name: &'static str) -> Self {
        Self {
            name,
            started: std::time::Instant::now(),
        }
    }

    /// Records the duration and counts the call under `result`.
    pub(super) fn finish(self, result: &'static str) {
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
    pub(super) fn failed(self) {
        metrics::counter!(
            format!("plexspaces_workflow_ddb_{}_errors_total", self.name),
            "backend" => "dynamodb"
        )
        .increment(1);
    }
}

/// Runs `jobs` with at most `limit` in flight and returns their results in completion order.
/// The first failure is returned and the jobs still running are aborted.
pub(super) async fn run_bounded<T, F>(jobs: Vec<F>, limit: usize) -> Result<Vec<T>, WorkflowError>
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
        let outcome =
            joined.map_err(|e| WorkflowError::Storage(format!("DynamoDB task failed: {}", e)))?;
        results.push(outcome?);
    }
}

/// A DynamoDB Query that is read a bounded number of items at a time (see [`query_items`]).
#[derive(Clone)]
pub(super) struct QuerySpec {
    pub(super) table: String,
    pub(super) index: Option<&'static str>,
    pub(super) consistent: bool,
    pub(super) key_condition: String,
    pub(super) filter: Option<String>,
    pub(super) projection: Option<&'static str>,
    pub(super) names: Vec<(&'static str, &'static str)>,
    pub(super) values: Vec<(String, AttributeValue)>,
    /// Client-side condition: keep only items whose `pk` starts with this. Used where the
    /// condition cannot be a `FilterExpression` (it names an attribute that is a key of the
    /// table but not of the queried index).
    pub(super) pk_prefix: Option<String>,
}

impl QuerySpec {
    pub(super) fn new(table: String, key_condition: impl Into<String>) -> Self {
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

    pub(super) fn index(mut self, index: &'static str) -> Self {
        self.index = Some(index);
        self
    }

    pub(super) fn consistent(mut self) -> Self {
        self.consistent = true;
        self
    }

    pub(super) fn filter(mut self, expression: String) -> Self {
        self.filter = Some(expression);
        self
    }

    pub(super) fn project(mut self, expression: &'static str) -> Self {
        self.projection = Some(expression);
        self
    }

    pub(super) fn name(mut self, placeholder: &'static str, attribute: &'static str) -> Self {
        self.names.push((placeholder, attribute));
        self
    }

    pub(super) fn value(mut self, placeholder: impl Into<String>, value: AttributeValue) -> Self {
        self.values.push((placeholder.into(), value));
        self
    }

    pub(super) fn pk_prefix(mut self, prefix: Option<String>) -> Self {
        self.pk_prefix = prefix;
        self
    }

    /// One `Query` request of this spec, evaluating at most `limit` items after `start`.
    pub(super) fn request(
        &self,
        client: &DynamoDbClient,
        limit: usize,
        start: Option<Item>,
    ) -> QueryFluentBuilder {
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
pub(super) struct Read {
    /// The matching items, in key order, at most the `want` asked for.
    pub(super) items: Vec<Item>,
    /// `None`: the query ended, there is nothing after `items`. `Some(key)`: more may follow,
    /// and `key` is the `LastEvaluatedKey` DynamoDB returned with the last request: everything
    /// before it was evaluated (it can lie beyond the last item when a filter removed items).
    pub(super) resume: Option<Item>,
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
pub(super) async fn query_items(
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
            super::super::transient::sdk_error("DynamoDB query failed", &e)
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
pub(super) fn next_stale_cursors(
    cursors: &[StaleCursor],
    streams: &[StreamOutcome<StaleKey>],
) -> Vec<StaleCursor> {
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
            Some(StaleCursor {
                shard: cursor.shard.clone(),
                after,
            })
        })
        .collect()
}

/// A [`Read`] of an execution index partition as a stream for [`merge`], keyed by `created_key`;
/// its horizon is the `created_key` of the `LastEvaluatedKey`.
pub(super) fn execution_stream(read: Read) -> Stream<String, Item> {
    let key = |item: &Item| DynamoDBWorkflowStorage::string_attr(item, "created_key").to_string();
    Stream {
        horizon: read.resume.as_ref().map(key),
        items: read
            .items
            .into_iter()
            .map(|item| (key(&item), item))
            .collect(),
    }
}
