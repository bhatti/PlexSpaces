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

//! DynamoDB backend of the object registry (feature `ddb-backend`).
//!
//! Design:
//! - Registration items: partition key
//!   `pk = {tenant byte length}.{tenant}/{namespace byte length}.{namespace}/{object_type}/{object_id}`
//!   isolates tenants and object kinds; the length prefixes make it injective for any
//!   characters in the names. Sort key `sk = "REG"`. Items also carry `tenant_id`, `namespace`,
//!   `alias`, `max_heartbeat_failures` and `heartbeat_failure_count` attributes.
//! - Alias claims: an alias is unique per tenant and namespace. The holder is recorded in a
//!   separate item `pk = ALIAS#{scope}/{alias}`, `sk = "ALIAS"`, `owner_pk = <holder's pk>`,
//!   written in the same transaction as the registration with the condition "absent, or
//!   already ours". Two writers racing for one alias cannot both win, and a lookup by alias is
//!   a strongly consistent point read instead of an eventually consistent index query.
//! - GSIs (see `schema` for the projections): `type_index` (`tenant_namespace`,
//!   `object_type_id`) serves discover by type within one scope, `node_index` (`node_id`,
//!   `tenant_namespace`) serves node-death cascades and discovers that name a node, across
//!   tenants for the system scope (the registrations come from a batch get by table key).
//! - Heartbeats change no heartbeat attribute the indexes project; re-writing the unchanged
//!   HEALTHY status leaves the index entries alone. Stale detection and heartbeat-range
//!   discovery are filtered scans.
//! - Updates never create items: every update carries `attribute_exists(pk)`, so an update of a
//!   missing or deleted object is `NotFound` instead of leaving a partial item behind.
//! - The table and its GSIs are created on start-up when missing. There are no migrations: a
//!   table created by an older layout fails the start-up check and must be dropped and
//!   recreated.
//! - `item` owns the item layout, `discover` the query planning, `paging` the page following
//!   (DynamoDB filters after `Limit`), `schema` table and index definitions, `write` the put
//!   transaction and conditional updates, `read` the paged scans and queries.

mod discover;
mod item;
mod paging;
mod read;
mod schema;
#[cfg(test)]
mod tests;
mod write;

use self::discover::{
    discover_route, fetch_limit, is_index_query, plan_node_cascade, plan_query, plan_scan,
    plan_stale, DiscoverRoute,
};
use self::item::{
    failure_already_recorded, make_alias_pk, make_pk, make_tenant_namespace, number,
    parse_merged_registration, string, string_attribute, ALIAS_SORT_KEY, SORT_KEY,
};
use self::paging::count_pages;
use self::write::plan_put;
use super::scope::own_tenant_only;
use super::types::counts_heartbeat_failures;
use super::{
    keyset_cursor, DiscoverFilter, HeartbeatFailure, ObjectRegistryRepository, RepositoryError,
    RepositoryResult,
};
use async_trait::async_trait;
use aws_sdk_dynamodb::{
    types::{Delete, Select, TransactWriteItem},
    Client as DynamoDbClient,
};
use plexspaces_common::{Clock, RequestContext, RequestContextExt};
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectRegistration, ObjectType};
use plexspaces_service_traits::{HeartbeatFailureOutcome, StaleObservation};
use std::sync::Arc;
use tracing::instrument;

/// Attempts of the compare-and-set that records a heartbeat failure before giving up; each
/// retry means another writer changed the item in between, so exhausting them is not expected.
const MAX_FAILURE_CAS_ATTEMPTS: usize = 8;

/// Items read per index page by the node-death cascade.
const CASCADE_PAGE_SIZE: i32 = 200;

/// Items of a cascade page updated concurrently.
const CASCADE_CONCURRENCY: usize = 16;

fn storage(err: impl ToString) -> RepositoryError {
    RepositoryError::Storage(err.to_string())
}

/// DynamoDB Object Registry Repository.
#[derive(Clone)]
pub struct DynamoDBObjectRegistryRepository {
    client: DynamoDbClient,
    table_name: String,
    /// Source of every timestamp the repository writes or compares (`updated_at`, staleness).
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for DynamoDBObjectRegistryRepository {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DynamoDBObjectRegistryRepository")
            .field("table_name", &self.table_name)
            .finish_non_exhaustive()
    }
}

impl DynamoDBObjectRegistryRepository {
    /// Connects to DynamoDB in `region` (optionally at `endpoint_url`, e.g. DynamoDB Local)
    /// and creates the table when it does not exist; timestamps come from `clock`.
    pub async fn new(
        region: String,
        table_name: String,
        endpoint_url: Option<String>,
        clock: Arc<dyn Clock>,
    ) -> RepositoryResult<Self> {
        let loader = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new(region));
        let config = match &endpoint_url {
            Some(endpoint) => loader.endpoint_url(endpoint).load().await,
            None => loader.load().await,
        };

        let repo = Self {
            client: DynamoDbClient::new(&config),
            table_name,
            clock,
        };
        schema::ensure_table_exists(&repo.client, &repo.table_name).await?;
        Ok(repo)
    }

    /// The injected clock's current time in Unix seconds.
    fn now_unix(&self) -> i64 {
        self.clock.now_ms() / 1000
    }

    fn pk(ctx: &RequestContext, object_type: ObjectType, object_id: &str) -> String {
        make_pk(
            ctx.tenant_id(),
            ctx.namespace(),
            object_type as i32,
            object_id,
        )
    }
}

#[async_trait]
impl ObjectRegistryRepository for DynamoDBObjectRegistryRepository {
    #[instrument(skip(self, ctx, registration), fields(tenant_id = %ctx.tenant_id(), object_id = %registration.object_id))]
    async fn put(
        &self,
        ctx: &RequestContext,
        registration: &ObjectRegistration,
    ) -> RepositoryResult<()> {
        let object_type = ObjectType::try_from(registration.object_type)
            .unwrap_or(ObjectType::ObjectTypeUnspecified);
        let pk = Self::pk(ctx, object_type, &registration.object_id);
        let previous_alias = self.stored_alias(&pk).await?;
        let plan = plan_put(
            ctx,
            registration,
            previous_alias.as_deref(),
            self.now_unix(),
        );
        if plan.claim.is_none() && plan.release.is_none() {
            self.client
                .put_item()
                .table_name(&self.table_name)
                .set_item(Some(plan.registration))
                .send()
                .await
                .map_err(storage)?;
            return Ok(());
        }
        self.put_transaction(plan, &registration.object_id).await
    }

    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), object_id = %object_id))]
    async fn get(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> RepositoryResult<Option<ObjectRegistration>> {
        let result = self
            .client
            .get_item()
            .table_name(&self.table_name)
            .key("pk", string(Self::pk(ctx, object_type, object_id)))
            .key("sk", string(SORT_KEY))
            .send()
            .await
            .map_err(storage)?;
        Ok(result
            .item()
            .map(parse_merged_registration)
            .transpose()?
            .flatten())
    }

    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), object_id = %object_id))]
    async fn delete(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> RepositoryResult<()> {
        let pk = Self::pk(ctx, object_type, object_id);
        let registration_delete = Delete::builder()
            .table_name(&self.table_name)
            .key("pk", string(&pk))
            .key("sk", string(SORT_KEY))
            .build()
            .map_err(storage)?;
        let mut writes = vec![TransactWriteItem::builder()
            .delete(registration_delete)
            .build()];
        if let Some(alias) = self.stored_alias(&pk).await? {
            let claim_pk = make_alias_pk(ctx.tenant_id(), ctx.namespace(), &alias);
            writes.push(self.release_claim(&claim_pk, &pk)?);
        }
        self.client
            .transact_write_items()
            .set_transact_items(Some(writes))
            .send()
            .await
            .map_err(storage)?;
        Ok(())
    }

    #[instrument(skip(self, ctx, filter), fields(tenant_id = %ctx.tenant_id()))]
    async fn discover(
        &self,
        ctx: &RequestContext,
        filter: &DiscoverFilter,
        offset: usize,
        limit: usize,
    ) -> RepositoryResult<Vec<ObjectRegistration>> {
        // The cursor is validated first so a bad one is refused whatever the namespace scope.
        let cursor = keyset_cursor(ctx, filter, offset)?;
        if filter.matches_no_namespace() {
            return Ok(Vec::new());
        }
        if let Some(cursor) = cursor {
            return self
                .discover_keyset(ctx, filter, cursor.key().cloned(), limit)
                .await;
        }
        match discover_route(ctx, filter) {
            DiscoverRoute::TypeIndex => self.discover_by_index(ctx, filter, offset, limit).await,
            DiscoverRoute::NodeIndex(node_id) => {
                self.discover_by_node_index(ctx, node_id, filter, offset, limit)
                    .await
            }
            DiscoverRoute::Table => self.discover_by_scan(ctx, filter, offset, limit).await,
        }
    }

    /// One `UpdateItem`: heartbeat time, failure count and health are set together, so a
    /// concurrent failure is ordered entirely before or after it. Writing HEALTHY over HEALTHY
    /// leaves the index entries untouched.
    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), object_id = %object_id))]
    async fn record_heartbeat(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
        timestamp: i64,
    ) -> RepositoryResult<()> {
        self.update_existing(
            ctx,
            object_type,
            object_id,
            "SET last_heartbeat = :hb, updated_at = :ua, heartbeat_failure_count = :zero, \
             health_status = :healthy REMOVE failure_slot",
            &[
                (":hb", number(timestamp)),
                (":ua", number(self.now_unix())),
                (":zero", number(0)),
                (":healthy", number(HealthStatus::HealthStatusHealthy as i32)),
            ],
        )
        .await
    }

    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), object_id = %object_id))]
    async fn update_health_status(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
        status: HealthStatus,
    ) -> RepositoryResult<()> {
        self.update_existing(
            ctx,
            object_type,
            object_id,
            "SET health_status = :hs, updated_at = :ua",
            &[
                (":hs", number(status as i32)),
                (":ua", number(self.now_unix())),
            ],
        )
        .await
    }

    /// Counts the matches with DynamoDB's own `COUNT`, following every page, so the answer is
    /// exact however large the registry is.
    #[instrument(skip(self, ctx, filter), fields(tenant_id = %ctx.tenant_id()))]
    async fn count(
        &self,
        ctx: &RequestContext,
        filter: &DiscoverFilter,
    ) -> RepositoryResult<usize> {
        if filter.matches_no_namespace() {
            return Ok(0);
        }
        if is_index_query(ctx, filter) {
            let plan = plan_query(
                make_tenant_namespace(ctx.tenant_id(), ctx.namespace()),
                filter,
            );
            return count_pages(|start_key| {
                let query = self
                    .client
                    .query()
                    .table_name(&self.table_name)
                    .index_name(plan.index_name)
                    .key_condition_expression(&plan.key_condition)
                    .set_filter_expression(plan.filter_expression.clone())
                    .set_expression_attribute_values(Some(plan.values.clone()))
                    .select(Select::Count)
                    .set_exclusive_start_key(start_key);
                async move {
                    let page = query.send().await.map_err(storage)?;
                    Ok((page.count() as usize, page.last_evaluated_key().cloned()))
                }
            })
            .await;
        }
        let plan = plan_scan(ctx, filter);
        count_pages(|start_key| {
            let mut scan = self
                .client
                .scan()
                .table_name(&self.table_name)
                .select(Select::Count)
                .set_filter_expression(plan.filter_expression.clone())
                .set_expression_attribute_values(Some(plan.values.clone()))
                .set_exclusive_start_key(start_key);
            if !plan.names.is_empty() {
                scan = scan.set_expression_attribute_names(Some(plan.names.clone()));
            }
            async move {
                let page = scan.send().await.map_err(storage)?;
                Ok((page.count() as usize, page.last_evaluated_key().cloned()))
            }
        })
        .await
    }

    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), object_type = ?object_type))]
    async fn list_tenant_ids_by_object_type(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        offset: usize,
        limit: usize,
    ) -> RepositoryResult<Vec<String>> {
        if let Some(own) = own_tenant_only(ctx) {
            return Ok(own);
        }
        let tenant_ids = self.tenant_ids_of_type(ctx, object_type).await?;
        Ok(tenant_ids.into_iter().skip(offset).take(limit).collect())
    }

    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), object_type = ?object_type))]
    async fn count_tenant_ids_by_object_type(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
    ) -> RepositoryResult<usize> {
        if let Some(own) = own_tenant_only(ctx) {
            return Ok(own.len());
        }
        Ok(self.tenant_ids_of_type(ctx, object_type).await?.len())
    }

    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), object_id = %object_id))]
    async fn exists(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> RepositoryResult<bool> {
        let result = self
            .client
            .get_item()
            .table_name(&self.table_name)
            .key("pk", string(Self::pk(ctx, object_type, object_id)))
            .key("sk", string(SORT_KEY))
            .projection_expression("pk")
            .send()
            .await
            .map_err(storage)?;
        Ok(result.item().is_some())
    }

    /// Reads the alias claim item and then its holder, both strongly consistent. Claim and
    /// holder are written and deleted in one transaction, so a claim always has its holder.
    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), alias = %alias))]
    async fn get_by_alias(
        &self,
        ctx: &RequestContext,
        alias: &str,
    ) -> RepositoryResult<Option<ObjectRegistration>> {
        if alias.is_empty() {
            return Ok(None);
        }
        let claim_pk = make_alias_pk(ctx.tenant_id(), ctx.namespace(), alias);
        let claim = self
            .client
            .get_item()
            .table_name(&self.table_name)
            .key("pk", string(&claim_pk))
            .key("sk", string(ALIAS_SORT_KEY))
            .consistent_read(true)
            .send()
            .await
            .map_err(storage)?;
        let Some(owner_pk) = claim
            .item()
            .and_then(|item| string_attribute(item, "owner_pk"))
            .map(str::to_string)
        else {
            return Ok(None);
        };

        let holder = self
            .client
            .get_item()
            .table_name(&self.table_name)
            .key("pk", string(&owner_pk))
            .key("sk", string(SORT_KEY))
            .consistent_read(true)
            .send()
            .await
            .map_err(storage)?;
        Ok(holder
            .item()
            .map(parse_merged_registration)
            .transpose()?
            .flatten())
    }

    /// DynamoDB cannot compute the status inside an update expression, so the failure is
    /// written compare-and-set on the failure count that was read: a heartbeat (which resets
    /// the count) or a concurrent failure makes the write fail and the cycle starts over from a
    /// fresh read, so a stale read can never overwrite restored health. An object that is not
    /// HEALTHY or DEGRADED is left as it is (see `HeartbeatFailure`). Fails with `NotFound`
    /// when the object does not exist.
    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), object_id = %object_id))]
    async fn record_heartbeat_failure(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> RepositoryResult<HeartbeatFailure> {
        for _ in 0..MAX_FAILURE_CAS_ATTEMPTS {
            let current = self
                .read_consistent(ctx, object_type.clone(), object_id)
                .await?
                .ok_or_else(|| RepositoryError::NotFound(object_id.to_string()))?;
            let outcome = HeartbeatFailure::after(&current);
            if !counts_heartbeat_failures(current.health_status) {
                return Ok(outcome);
            }
            if self
                .store_failure_if_unchanged(
                    ctx,
                    object_type.clone(),
                    object_id,
                    current.heartbeat_failure_count,
                    &outcome,
                    None,
                )
                .await?
            {
                return Ok(outcome);
            }
        }
        Err(RepositoryError::Storage(format!(
            "heartbeat failure of {object_id} kept racing with other writers"
        )))
    }

    /// The same read-then-conditional-write cycle, with the observation as extra guards of the
    /// write (see `store_failure_if_unchanged`). A re-read that finds the failure already
    /// counted ends the cycle as `AlreadyRecorded`; a lost race on the failure count alone
    /// retries from a fresh read.
    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), object_id = %object_id))]
    async fn record_stale_heartbeat_failure(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
        observed: StaleObservation,
    ) -> RepositoryResult<HeartbeatFailureOutcome> {
        for _ in 0..MAX_FAILURE_CAS_ATTEMPTS {
            let item = self
                .read_consistent_item(ctx, object_type.clone(), object_id)
                .await?;
            let current = item
                .as_ref()
                .map(parse_merged_registration)
                .transpose()?
                .flatten()
                .ok_or_else(|| RepositoryError::NotFound(object_id.to_string()))?;
            let outcome = HeartbeatFailure::after(&current);
            let already = !counts_heartbeat_failures(current.health_status)
                || item
                    .as_ref()
                    .is_some_and(|item| failure_already_recorded(item, &observed));
            if already {
                return Ok(HeartbeatFailureOutcome::AlreadyRecorded(outcome.status));
            }
            if self
                .store_failure_if_unchanged(
                    ctx,
                    object_type.clone(),
                    object_id,
                    current.heartbeat_failure_count,
                    &outcome,
                    Some(&observed),
                )
                .await?
            {
                return Ok(HeartbeatFailureOutcome::Recorded(outcome.status));
            }
        }
        Err(RepositoryError::Storage(format!(
            "heartbeat failure of {object_id} kept racing with other writers"
        )))
    }

    fn clock(&self) -> &dyn Clock {
        self.clock.as_ref()
    }

    /// Marks every live object on `node_id` DEAD. The system scope reaches every tenant through
    /// `node_index`; any other scope only its own tenant and namespace. Each item is updated
    /// individually because DynamoDB has no bulk update.
    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), node_id = %node_id))]
    async fn mark_dead_by_node_id(
        &self,
        ctx: &RequestContext,
        node_id: &str,
    ) -> RepositoryResult<u64> {
        // One index page at a time, so a node hosting millions of objects never has them all
        // in memory; the continuation key skips the entries the filter keeps rejecting.
        let plan = plan_node_cascade(ctx, node_id);
        let mut updated = 0u64;
        let mut start_key = None;
        loop {
            let (items, next) = self
                .query_page(&plan, Some(CASCADE_PAGE_SIZE), start_key)
                .await?;
            updated += self.mark_items_dead(items, node_id).await?;
            match next {
                Some(key) => start_key = Some(key),
                None => return Ok(updated),
            }
        }
    }

    /// Finds HEALTHY or DEGRADED registrations whose heartbeat is older than
    /// `threshold_seconds`. The system scope scans every tenant; this is how the heartbeat
    /// monitor runs.
    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), threshold_seconds = %threshold_seconds, limit = %limit))]
    async fn find_stale_heartbeats(
        &self,
        ctx: &RequestContext,
        threshold_seconds: i64,
        object_type: Option<ObjectType>,
        limit: usize,
    ) -> RepositoryResult<Vec<ObjectRegistration>> {
        let plan = plan_stale(
            ctx,
            self.now_unix() - threshold_seconds,
            object_type.as_ref(),
        );
        let items = self
            .scan_pages(
                limit,
                fetch_limit(0, limit)?,
                None,
                plan.filter_expression,
                plan.names,
                plan.values,
            )
            .await?;
        let mut registrations = Vec::new();
        for item in &items {
            registrations.extend(parse_merged_registration(item)?);
        }
        Ok(registrations)
    }
}
