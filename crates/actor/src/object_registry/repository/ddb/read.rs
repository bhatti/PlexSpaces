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

//! Reads of the DynamoDB object registry: discover by scan or index, the paged scans and
//! queries behind it, tenant listing, and marking an item DEAD.

use super::super::{fill_keyset_page, DiscoverFilter, KeysetBatch, RepositoryResult};
use super::discover::{
    discover_route, fetch_limit, page_registrations, plan_node_discover, plan_query, plan_scan,
    DiscoverRoute, QueryPlan, LIVE_ON_NODE_CONDITION,
};
use super::item::{
    heartbeat_in_range, keyset_start_key, make_tenant_namespace, number, object_key,
    parse_merged_registration, string, string_attribute, table_key, Item, PagedSource,
};
use super::paging::{collect_pages, get_all, Page, BATCH_GET_LIMIT};
use super::write::CONDITION_FAILED;
use super::{storage, DynamoDBObjectRegistryRepository};
use aws_sdk_dynamodb::{
    error::ProvideErrorMetadata,
    types::{AttributeValue, KeysAndAttributes},
};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectRegistration, ObjectType};
use plexspaces_service_traits::ObjectKey;
use std::collections::{BTreeSet, HashMap};

impl DynamoDBObjectRegistryRepository {
    /// Discover for callers wider than one tenant and namespace, or asking for heartbeat
    /// ranges: a filtered table scan.
    pub(super) async fn discover_by_scan(
        &self,
        ctx: &RequestContext,
        filter: &DiscoverFilter,
        offset: usize,
        limit: usize,
    ) -> RepositoryResult<Vec<ObjectRegistration>> {
        let plan = plan_scan(ctx, filter);
        let page_size = fetch_limit(offset, limit)?;
        let items = self
            .scan_pages(
                offset + limit,
                page_size,
                None,
                plan.filter_expression,
                plan.names,
                plan.values,
            )
            .await?;
        page_registrations(&items, filter, offset, limit)
    }

    /// Discover for a caller confined to one tenant and namespace: a GSI query.
    pub(super) async fn discover_by_index(
        &self,
        ctx: &RequestContext,
        filter: &DiscoverFilter,
        offset: usize,
        limit: usize,
    ) -> RepositoryResult<Vec<ObjectRegistration>> {
        let plan = plan_query(
            make_tenant_namespace(ctx.tenant_id(), ctx.namespace()),
            filter,
        );
        let page_size = fetch_limit(offset, limit)?;
        let items = self
            .query_pages(&plan, offset + limit, Some(page_size), None)
            .await?;
        page_registrations(&items, filter, offset, limit)
    }

    /// Discover that names a node: a query on the node index, whose entries carry the filter's
    /// attributes but no registration, then a batch get of the registrations of the entries
    /// that matched. Heartbeat ranges and blob fields are checked on those items; the offset
    /// counts the registrations that passed every filter.
    pub(super) async fn discover_by_node_index(
        &self,
        ctx: &RequestContext,
        node_id: &str,
        filter: &DiscoverFilter,
        offset: usize,
        limit: usize,
    ) -> RepositoryResult<Vec<ObjectRegistration>> {
        let mut results = Vec::new();
        if limit == 0 {
            return Ok(results);
        }
        let plan = plan_node_discover(ctx, node_id, filter);
        let page_size = fetch_limit(0, limit.min(BATCH_GET_LIMIT))?;
        let mut to_skip = offset;
        let mut start_key = None;
        loop {
            let (entries, next) = self.query_page(&plan, Some(page_size), start_key).await?;
            for item in self.get_registration_items(&entries).await? {
                if !heartbeat_in_range(&item, filter) {
                    continue;
                }
                let Some(registration) = parse_merged_registration(&item)? else {
                    continue;
                };
                if !filter.matches_blob_fields(&registration) {
                    continue;
                }
                if to_skip > 0 {
                    to_skip -= 1;
                    continue;
                }
                results.push(registration);
                if results.len() == limit {
                    return Ok(results);
                }
            }
            match next {
                Some(key) => start_key = Some(key),
                None => return Ok(results),
            }
        }
    }

    /// The table items of index entries, in the order of the entries. An entry whose item was
    /// deleted since the index was read, or that carries no table key, yields nothing.
    pub(super) async fn get_registration_items(
        &self,
        entries: &[Item],
    ) -> RepositoryResult<Vec<Item>> {
        let mut by_pk: HashMap<String, Item> = HashMap::with_capacity(entries.len());
        for chunk in entries.chunks(BATCH_GET_LIMIT) {
            let keys: Vec<Item> = chunk.iter().filter_map(table_key).collect();
            let items = get_all(keys, |keys| self.batch_get(keys)).await?;
            for item in items {
                if let Some(pk) = string_attribute(&item, "pk") {
                    by_pk.insert(pk.to_string(), item);
                }
            }
        }
        Ok(entries
            .iter()
            .filter_map(|entry| string_attribute(entry, "pk").and_then(|pk| by_pk.remove(pk)))
            .collect())
    }

    /// One `BatchGetItem`: the items found and the keys DynamoDB left unprocessed. Reads are
    /// consistent, so the health a caller sees matches `get`.
    async fn batch_get(&self, keys: Vec<Item>) -> RepositoryResult<(Vec<Item>, Vec<Item>)> {
        let request = KeysAndAttributes::builder()
            .set_keys(Some(keys))
            .consistent_read(true)
            .build()
            .map_err(storage)?;
        let response = self
            .client
            .batch_get_item()
            .request_items(&self.table_name, request)
            .send()
            .await
            .map_err(storage)?;
        let found = response
            .responses()
            .and_then(|tables| tables.get(&self.table_name))
            .cloned()
            .unwrap_or_default();
        let unprocessed = response
            .unprocessed_keys()
            .and_then(|tables| tables.get(&self.table_name))
            .map(|keys| keys.keys().to_vec())
            .unwrap_or_default();
        Ok((found, unprocessed))
    }

    /// Keyset page of a discover: up to `limit` registrations after `after`, read from the
    /// type index for a caller confined to one tenant and namespace (index sort-key order), from
    /// the node index when the filter names a node (node index order), and by table scan
    /// otherwise (stable scan order). The start key is rebuilt from the logical key, so the
    /// cursor carries no DynamoDB internals. The three orders differ; a cursor is only valid for
    /// the same filter and scope that produced it.
    pub(super) async fn discover_keyset(
        &self,
        ctx: &RequestContext,
        filter: &DiscoverFilter,
        after: Option<ObjectKey>,
        limit: usize,
    ) -> RepositoryResult<Vec<ObjectRegistration>> {
        let route = discover_route(ctx, filter);
        let query_plan = match route {
            DiscoverRoute::TypeIndex => Some(plan_query(
                make_tenant_namespace(ctx.tenant_id(), ctx.namespace()),
                filter,
            )),
            DiscoverRoute::NodeIndex(node_id) => Some(plan_node_discover(ctx, node_id, filter)),
            DiscoverRoute::Table => None,
        };
        let scan_plan = (route == DiscoverRoute::Table).then(|| plan_scan(ctx, filter));
        let (query_plan, scan_plan) = (&query_plan, &scan_plan);
        fill_keyset_page(filter, limit, after, |after, size| async move {
            let page_size = fetch_limit(0, size)?;
            let source = match route {
                DiscoverRoute::TypeIndex => PagedSource::TypeIndex,
                DiscoverRoute::NodeIndex(node_id) => PagedSource::NodeIndex(node_id),
                DiscoverRoute::Table => PagedSource::Table,
            };
            let start_key = after.as_ref().map(|key| keyset_start_key(key, source));
            let items = match (query_plan, scan_plan) {
                (Some(plan), _) => {
                    self.query_pages(plan, size, Some(page_size), start_key)
                        .await?
                }
                (None, Some(plan)) => {
                    self.scan_pages(
                        size,
                        page_size,
                        start_key,
                        plan.filter_expression.clone(),
                        plan.names.clone(),
                        plan.values.clone(),
                    )
                    .await?
                }
                (None, None) => Vec::new(),
            };
            let last_key = items.last().and_then(object_key);
            let fetched = items.len();
            // Node index entries carry no registration: read the items, then apply the filters
            // the entries could not (heartbeat range).
            let items = if matches!(route, DiscoverRoute::NodeIndex(_)) {
                self.get_registration_items(&items)
                    .await?
                    .into_iter()
                    .filter(|item| heartbeat_in_range(item, filter))
                    .collect()
            } else {
                items
            };
            let mut registrations = Vec::with_capacity(items.len());
            for item in &items {
                // A partial write of an older layout has no blob and is not a registration.
                registrations.extend(parse_merged_registration(item)?);
            }
            Ok(KeysetBatch {
                registrations,
                last_key,
                fetched,
            })
        })
        .await
    }

    /// Scans, following pages until `wanted` items matched the filter or the table ended.
    pub(super) async fn scan_pages(
        &self,
        wanted: usize,
        page_size: i32,
        start_key: Option<Item>,
        filter_expression: Option<String>,
        names: HashMap<String, String>,
        values: HashMap<String, AttributeValue>,
    ) -> RepositoryResult<Vec<Item>> {
        collect_pages(wanted, start_key, |start_key| {
            let mut scan = self
                .client
                .scan()
                .table_name(&self.table_name)
                .limit(page_size)
                .set_exclusive_start_key(start_key);
            if let Some(expression) = &filter_expression {
                scan = scan.filter_expression(expression);
            }
            if !names.is_empty() {
                scan = scan.set_expression_attribute_names(Some(names.clone()));
            }
            if !values.is_empty() {
                scan = scan.set_expression_attribute_values(Some(values.clone()));
            }
            async move {
                let page = scan.send().await.map_err(storage)?;
                Ok((page.items().to_vec(), page.last_evaluated_key().cloned()))
            }
        })
        .await
    }

    /// Queries a GSI, following pages until `wanted` items matched or the partition ended.
    pub(super) async fn query_pages(
        &self,
        plan: &QueryPlan,
        wanted: usize,
        page_size: Option<i32>,
        start_key: Option<Item>,
    ) -> RepositoryResult<Vec<Item>> {
        collect_pages(wanted, start_key, |start_key| {
            self.query_page(plan, page_size, start_key)
        })
        .await
    }

    /// Reads one page of a GSI query and the key to continue from (`None` on the last page).
    pub(super) async fn query_page(
        &self,
        plan: &QueryPlan,
        page_size: Option<i32>,
        start_key: Option<Item>,
    ) -> RepositoryResult<Page> {
        let page = self
            .client
            .query()
            .table_name(&self.table_name)
            .index_name(plan.index_name)
            .key_condition_expression(&plan.key_condition)
            .set_filter_expression(plan.filter_expression.clone())
            .set_expression_attribute_names((!plan.names.is_empty()).then(|| plan.names.clone()))
            .set_expression_attribute_values(Some(plan.values.clone()))
            .set_limit(page_size)
            .set_exclusive_start_key(start_key)
            .send()
            .await
            .map_err(storage)?;
        Ok((page.items().to_vec(), page.last_evaluated_key().cloned()))
    }

    /// Sets the given items DEAD, [`CASCADE_CONCURRENCY`](super::CASCADE_CONCURRENCY) at a time,
    /// and returns how many were still there to update.
    pub(super) async fn mark_items_dead(
        &self,
        items: Vec<Item>,
        node_id: &str,
    ) -> RepositoryResult<u64> {
        let mut updated = 0;
        for chunk in items.chunks(super::CASCADE_CONCURRENCY) {
            let mut updates = tokio::task::JoinSet::new();
            for item in chunk {
                let (repository, item, node_id) = (self.clone(), item.clone(), node_id.to_string());
                updates.spawn(async move { repository.mark_item_dead(&item, &node_id).await });
            }
            while let Some(result) = updates.join_next().await {
                let marked = result.map_err(storage)??;
                updated += u64::from(marked);
            }
        }
        Ok(updated)
    }

    /// Sets one scanned/queried item DEAD by its primary key. False when the item carries no
    /// usable key, was deleted since it was read (nothing is created for it), or no longer
    /// qualifies: the condition re-checks what the index query selected it by (still on
    /// `node_id`, still live), so an object that moved to another node or was stopped since
    /// the read is not declared dead by a stale index entry.
    pub(super) async fn mark_item_dead(
        &self,
        item: &Item,
        node_id: &str,
    ) -> RepositoryResult<bool> {
        let (Some(pk), Some(sk)) = (string_attribute(item, "pk"), string_attribute(item, "sk"))
        else {
            return Ok(false);
        };
        let result = self
            .client
            .update_item()
            .table_name(&self.table_name)
            .key("pk", string(pk))
            .key("sk", string(sk))
            .update_expression("SET health_status = :dead")
            .condition_expression(LIVE_ON_NODE_CONDITION)
            .expression_attribute_values(":nid", string(node_id))
            .expression_attribute_values(":h1", number(HealthStatus::HealthStatusHealthy as i32))
            .expression_attribute_values(":h2", number(HealthStatus::HealthStatusDegraded as i32))
            .expression_attribute_values(":h4", number(HealthStatus::HealthStatusStarting as i32))
            .expression_attribute_values(":dead", number(HealthStatus::HealthStatusDead as i32))
            .send()
            .await;
        match result {
            Ok(_) => Ok(true),
            Err(e) if e.code() == Some(CONDITION_FAILED) => Ok(false),
            Err(e) => Err(storage(e)),
        }
    }

    /// Distinct non-empty tenant ids among registrations of `object_type`, sorted. Every page of
    /// the scan is read, projecting the tenant column only.
    pub(super) async fn tenant_ids_of_type(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
    ) -> RepositoryResult<BTreeSet<String>> {
        let filter = DiscoverFilter {
            object_type: Some(object_type),
            ..Default::default()
        };
        let plan = plan_scan(ctx, &filter);
        let mut tenant_ids = BTreeSet::new();
        let mut start_key = None;
        loop {
            let mut scan = self
                .client
                .scan()
                .table_name(&self.table_name)
                .projection_expression("tenant_id")
                .set_exclusive_start_key(start_key)
                .set_filter_expression(plan.filter_expression.clone())
                .set_expression_attribute_values(Some(plan.values.clone()));
            if !plan.names.is_empty() {
                scan = scan.set_expression_attribute_names(Some(plan.names.clone()));
            }
            let page = scan.send().await.map_err(storage)?;
            tenant_ids.extend(
                page.items()
                    .iter()
                    .filter_map(|item| string_attribute(item, "tenant_id"))
                    .filter(|tenant| !tenant.is_empty())
                    .map(str::to_string),
            );
            match page.last_evaluated_key() {
                Some(key) => start_key = Some(key.clone()),
                None => return Ok(tenant_ids),
            }
        }
    }
}
