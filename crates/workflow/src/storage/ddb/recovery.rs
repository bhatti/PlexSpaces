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

//! Signals, stale-execution keys and the recovery scan.

use super::*;

impl DynamoDBWorkflowStorage {
    /// Helper: removes and returns the oldest signal named `signal_name` as
    /// `(signal_id, payload)`.
    ///
    /// The oldest key is read with a strongly consistent query and deleted with
    /// `attribute_exists`, returning the old item: of several consumers exactly one deletes a
    /// given signal and receives its payload, the others retry with the next signal. A failed
    /// delete returns no payload.
    pub(super) async fn take_oldest_signal(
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
                    super::super::transient::sdk_error("DynamoDB query failed", &e)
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
                    return Err(super::super::transient::sdk_error(
                        "DynamoDB delete_item failed",
                        &e,
                    ));
                }
            }
        }
    }

    /// Deletes the signal `item` of partition `pk` if it still exists and returns
    /// `(signal_id, payload)` of the deleted item.
    pub(super) async fn delete_signal(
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
            .key(
                "sk",
                AttributeValue::S(Self::string_attr(item, "sk").to_string()),
            )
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
    pub(super) fn stale_entry(
        item: &Item,
    ) -> Result<(i64, RequestContext, WorkflowExecution), WorkflowError> {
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
    pub(super) fn status_scope(
        ctx: &RequestContext,
        status: &ExecutionStatus,
    ) -> Result<String, WorkflowError> {
        Ok(format!(
            "{}{KEY_DELIMITER}{}",
            Self::tenant_namespace_key(ctx)?,
            status.as_sql_str()
        ))
    }

    /// The `node_owner` attribute (partition key of the `node_index`) of the executions node
    /// `node_id` owns in the caller's scope: `{tenant}#{namespace}#{node_id}`. The scope parts
    /// contain no `#`, so the first two delimiters end them whatever the node id holds.
    ///
    /// # Errors
    /// `InvalidDefinition` for a node id over [`MAX_NODE_ID_LEN`](super::MAX_NODE_ID_LEN): the
    /// key is a GSI partition key, limited to 2048 bytes, and every path that builds it (create,
    /// claim, release, the node filter) checks the id here.
    pub(super) fn node_owner(ctx: &RequestContext, node_id: &str) -> Result<String, WorkflowError> {
        require_node_id(node_id)?;
        Ok(format!(
            "{}{KEY_DELIMITER}{node_id}",
            Self::tenant_namespace_key(ctx)?
        ))
    }

    /// The partition of the recovery index for `status` and shard number `shard`.
    pub(super) fn recovery_shard_key(status: &ExecutionStatus, shard: u64) -> String {
        format!("{}#{}", status.as_sql_str(), shard)
    }

    /// The shard cursors a stale-scan token names, validated against the query: every cursor's
    /// shard must be a shard of a wanted status (each at most once), and a cursor with a
    /// position must be the key of an execution that hashes to that shard, with a heartbeat
    /// that is a number and a tenant and namespace that form a table key and, with `only_scope`,
    /// are that scope. Anything else is the shared malformed-token error (`INVALID_ARGUMENT`),
    /// never a DynamoDB validation error. A shard without a cursor in a continuation token is
    /// finished.
    pub(super) fn stale_cursors(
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
    pub(super) fn recovery_shard(status: &ExecutionStatus, execution_id: &str) -> Option<String> {
        is_in_flight(status)
            .then(|| Self::recovery_shard_key(status, stable_bucket(execution_id, RECOVERY_SHARDS)))
    }

    /// Helper: the item of a new PENDING execution.
    ///
    /// Every execution has a heartbeat from creation (as in the SQL backend) and, being
    /// PENDING, a `recovery_shard`: both key the `recovery_index`. `tenant_id` and `namespace`
    /// are kept separately so that the cross-tenant recovery scan need not split the composite
    /// key.
    pub(super) fn execution_item(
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
            (
                "pk".to_string(),
                AttributeValue::S(Self::composite_key(ctx, execution_id)?),
            ),
            ("sk".to_string(), text(EXECUTION_SORT_KEY)),
            ("execution_id".to_string(), text(execution_id)),
            ("definition_id".to_string(), text(definition_id)),
            ("definition_version".to_string(), text(definition_version)),
            // For the definition_index GSI; never changed after creation
            (
                "definition_ref".to_string(),
                AttributeValue::S(Self::definition_reference_key(
                    ctx,
                    definition_id,
                    definition_version,
                )?),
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
            (
                "created_key".to_string(),
                AttributeValue::S(created_key(now_secs, execution_id)),
            ),
            // Partition key of the status_index GSI, rewritten by every status write
            (
                "status_scope".to_string(),
                AttributeValue::S(Self::status_scope(ctx, &pending)?),
            ),
        ]);
        if let Some(shard) = Self::recovery_shard(&pending, execution_id) {
            item.insert("recovery_shard".to_string(), AttributeValue::S(shard));
        }
        if let Some(node) = node_id {
            item.insert("node_id".to_string(), text(node));
            // Partition key of the node_index GSI
            item.insert(
                "node_owner".to_string(),
                AttributeValue::S(Self::node_owner(ctx, node)?),
            );
        }
        if !labels.is_empty() {
            let labels = labels
                .iter()
                .map(|(key, value)| (key.clone(), text(value)))
                .collect();
            item.insert("labels".to_string(), AttributeValue::M(labels));
        }
        Ok(item)
    }

    /// Helper: the item of a definition.
    pub(super) fn definition_item(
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
            (
                "definition_id".to_string(),
                AttributeValue::S(def.id.clone()),
            ),
            (
                "version".to_string(),
                AttributeValue::S(def.version.clone()),
            ),
            ("name".to_string(), AttributeValue::S(def.name.clone())),
            (
                "definition_json".to_string(),
                AttributeValue::S(BASE64.encode(def.encode_to_vec())),
            ),
            (
                "created_at".to_string(),
                AttributeValue::N(now_secs.clone()),
            ),
            ("updated_at".to_string(), AttributeValue::N(now_secs)),
            (
                "schema_version".to_string(),
                AttributeValue::N(schema_version.to_string()),
            ),
        ]))
    }

    /// Helper: the query that lists the executions of ONE index partition in `created_key`
    /// order: the executions of the scope in one status (`status_index`, partition
    /// `status_scope`) or the executions of one node (`node_index`, partition `node_owner`).
    /// `statuses` (only for the node partition, whose items have any status) and
    /// `definition_id` are filters, repeated by [`query_items`] until the page is full or its
    /// round cap is hit. The continuation after the `created_key` `after` is a RANGE condition
    /// on the immutable sort key, so a cursor never names an item that has to still exist: an
    /// execution that changed status or owner since the previous page cannot invalidate it.
    pub(super) fn execution_query(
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
            let names: Vec<String> = (0..statuses.len())
                .map(|number| format!(":status{number}"))
                .collect();
            filters.push(format!("#status IN ({})", names.join(", ")));
            spec = spec.name("#status", "status");
            for (name, status) in names.into_iter().zip(statuses) {
                spec = spec.value(name, AttributeValue::S(status.as_sql_str().to_string()));
            }
        }
        if let Some(definition_id) = definition_id {
            filters.push("definition_id = :definition_id".to_string());
            spec = spec.value(
                ":definition_id",
                AttributeValue::S(definition_id.to_string()),
            );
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
    pub(super) async fn execution_streams(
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
                    let partition = (
                        STATUS_INDEX,
                        "status_scope",
                        Self::status_scope(ctx, status)?,
                    );
                    Ok(self.execution_query(partition, &[], definition_id, after))
                })
                .collect::<Result<_, _>>()?,
        };
        let jobs: Vec<_> = specs
            .into_iter()
            .map(|spec| {
                let client = self.client.clone();
                async move {
                    query_items(client, spec, None, want)
                        .await
                        .map(execution_stream)
                }
            })
            .collect();
        run_bounded(jobs, RECOVERY_QUERY_CONCURRENCY).await
    }

    /// Helper: the primary keys of the executions in partition `shard` of the recovery index
    /// whose heartbeat is older than `cutoff` (UNIX seconds), ordered by (heartbeat, table
    /// key), strictly after `start` (a heartbeat and table key) and at most `want` of them, and
    /// not backed off at `now`. The index projects the keys and `not_before`. With `pk_prefix` the entries of other scopes are dropped here,
    /// so they are never read from the table.
    pub(super) async fn query_recovery_shard(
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
            return Ok(Stream {
                items: Vec::new(),
                horizon: None,
            });
        }
        let spec = QuerySpec::new(
            table_name,
            "recovery_shard = :shard AND last_heartbeat < :cutoff",
        )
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
                (
                    "recovery_shard".to_string(),
                    AttributeValue::S(shard.clone()),
                ),
                (
                    "last_heartbeat".to_string(),
                    AttributeValue::N(key.heartbeat.to_string()),
                ),
                ("pk".to_string(), AttributeValue::S(key.pk())),
                (
                    "sk".to_string(),
                    AttributeValue::S(EXECUTION_SORT_KEY.to_string()),
                ),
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
    pub(super) async fn read_candidate(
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
                super::super::transient::sdk_error("DynamoDB get_item failed", &e)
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
    pub(super) async fn recovery_page(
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
                let scope =
                    RequestContext::new_without_auth(tenant_id.to_string(), namespace.to_string());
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

        let next = merged
            .more
            .then(|| next_stale_cursors(&cursors, &merged.streams));
        Ok((
            merged.emitted.into_iter().map(|(key, ())| key).collect(),
            next,
        ))
    }

    /// The token key of stale-scan cursors: per cursor `[shard, heartbeat ("" before the first
    /// entry of the shard), tenant, namespace, execution id]`.
    pub(super) fn stale_token_key(cursors: &[StaleCursor]) -> Vec<u8> {
        let heartbeats: Vec<String> = cursors
            .iter()
            .map(|cursor| {
                cursor
                    .after
                    .as_ref()
                    .map(|key| key.heartbeat.to_string())
                    .unwrap_or_default()
            })
            .collect();
        let mut fields: Vec<&str> = Vec::with_capacity(cursors.len() * STALE_CURSOR_FIELDS);
        for (cursor, heartbeat) in cursors.iter().zip(&heartbeats) {
            let (tenant, namespace, execution_id) =
                cursor.after.as_ref().map_or(("", "", ""), |key| {
                    (
                        key.tenant.as_str(),
                        key.namespace.as_str(),
                        key.execution_id.as_str(),
                    )
                });
            fields.extend([
                cursor.shard.as_str(),
                heartbeat.as_str(),
                tenant,
                namespace,
                execution_id,
            ]);
        }
        encode_key(&fields)
    }

    /// Helper: reads the nominated executions from the table (the page only, never the whole
    /// scan) and keeps those that are still in one of `statuses` with a heartbeat older than
    /// `cutoff`, in the order of `candidates`. An item that cannot be converted is skipped with a
    /// warning. A candidate that is gone or no longer stale is dropped, so the result can be
    /// shorter than `candidates`.
    pub(super) async fn confirmed_stale(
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
            stale.extend(
                entry.filter(|(last_seen, _, _)| {
                    still_in_flight && !backed_off && *last_seen < cutoff
                }),
            );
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
        Ok(stale
            .into_iter()
            .map(|(_, scope, execution)| (scope, execution))
            .collect())
    }

    /// Helper: up to [`RELEASE_PAGE_SIZE`] RUNNING executions owned by `node_id` in the caller's
    /// scope, from the eventually consistent `node_index`, continuing at `resume` (the
    /// `LastEvaluatedKey` DynamoDB returned with the previous page, never a synthesized key),
    /// and the `LastEvaluatedKey` to continue at, `None` when the node's partition ended.
    pub(super) async fn running_of_node(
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
    pub(super) async fn release_item(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        node_id: &str,
    ) -> Result<bool, WorkflowError> {
        let result = self
            .client
            .update_item()
            .table_name(self.executions_table())
            .key(
                "pk",
                AttributeValue::S(Self::composite_key(ctx, execution_id)?),
            )
            .key("sk", AttributeValue::S(EXECUTION_SORT_KEY.to_string()))
            .update_expression(
                "SET last_heartbeat = :epoch, updated_at = :now, version = version + :one, \
                 resume_attempts = :zero REMOVE node_id, node_owner, not_before",
            )
            .condition_expression(
                "attribute_exists(pk) AND #status = :running AND node_id = :node_id",
            )
            .expression_attribute_names("#status", "status")
            .expression_attribute_values(":epoch", AttributeValue::N("0".to_string()))
            .expression_attribute_values(":zero", AttributeValue::N("0".to_string()))
            .expression_attribute_values(
                ":now",
                AttributeValue::N(Utc::now().timestamp().to_string()),
            )
            .expression_attribute_values(":one", AttributeValue::N("1".to_string()))
            .expression_attribute_values(":node_id", AttributeValue::S(node_id.to_string()))
            .expression_attribute_values(
                ":running",
                AttributeValue::S(
                    ExecutionStatus::ExecutionStatusRunning
                        .as_sql_str()
                        .to_string(),
                ),
            )
            .send()
            .await;
        match result {
            Ok(_) => Ok(true),
            Err(e) if Self::condition_failed(&e) => Ok(false),
            Err(e) => {
                error!(error = %e, execution_id = %execution_id, "Failed to release execution");
                Err(super::super::transient::sdk_error(
                    "DynamoDB update_item failed",
                    &e,
                ))
            }
        }
    }
}
