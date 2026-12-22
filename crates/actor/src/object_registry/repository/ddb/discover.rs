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

//! Discover query planning for the DynamoDB object-registry table.
//!
//! A caller scoped to both a tenant and a namespace is served by a GSI query on
//! `tenant_namespace`; a discover that names a node (any scope, including the system scope and
//! heartbeat ranges) by a query on the node index plus a batch get of the registrations; any
//! other wider scope (the system scope, or an empty namespace) and any heartbeat-range filter
//! fall back to a filtered table scan. DynamoDB has no OFFSET, so every path fetches
//! `offset + limit` matches and skips in memory.
//!
//! Only the system scope (`RequestContext::is_system_admin`) reads across tenants: an admin of
//! a tenant is confined to that tenant like any other caller.

use super::item::{
    make_tenant_namespace, number, parse_merged_registration, string, tenant_scope_prefix, Item,
    SORT_KEY,
};
use super::schema::{NODE_INDEX, TYPE_INDEX};
use crate::object_registry::repository::{DiscoverFilter, RepositoryError, RepositoryResult};
use aws_sdk_dynamodb::types::AttributeValue;
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectRegistration, ObjectType};
use std::collections::HashMap;

/// Whether a discover can be answered from the type index: the caller is confined to one
/// tenant and namespace and no heartbeat range is asked for (heartbeats are not indexed). A
/// namespace restriction that excludes the caller's namespace leaves the index route: the scan
/// applies both conditions and answers empty.
pub(super) fn is_index_query(ctx: &RequestContext, filter: &DiscoverFilter) -> bool {
    !ctx.is_system_admin()
        && !ctx.tenant_id().is_empty()
        && !ctx.namespace().is_empty()
        && filter
            .namespaces
            .as_ref()
            .map_or(true, |names| names.iter().any(|n| n == ctx.namespace()))
        && filter.last_heartbeat_before.is_none()
        && filter.last_heartbeat_after.is_none()
}

/// How a discover is served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DiscoverRoute<'a> {
    /// The type index, for a caller confined to one tenant and namespace.
    TypeIndex,
    /// The node index of the node the filter names: any scope, including the system scope, and
    /// heartbeat ranges.
    NodeIndex(&'a str),
    /// A filtered table scan: nothing narrower serves the filter.
    Table,
}

/// Picks the cheapest read that serves `filter` for `ctx`. A scan applies DynamoDB's `Limit`
/// before its filter, so the system scope asking about one node must not scan.
pub(super) fn discover_route<'a>(
    ctx: &RequestContext,
    filter: &'a DiscoverFilter,
) -> DiscoverRoute<'a> {
    if is_index_query(ctx, filter) {
        DiscoverRoute::TypeIndex
    } else if let Some(node_id) = &filter.node_id {
        DiscoverRoute::NodeIndex(node_id)
    } else {
        DiscoverRoute::Table
    }
}

/// Filter expression, attribute-name aliases and values for the table-scan path.
///
/// `namespace` is a DynamoDB reserved word, so it is always referenced as `#ns`.
pub(super) struct ScanPlan {
    pub filter_expression: Option<String>,
    pub names: HashMap<String, String>,
    pub values: HashMap<String, AttributeValue>,
}

fn namespace_names() -> HashMap<String, String> {
    HashMap::from([("#ns".to_string(), "namespace".to_string())])
}

/// Condition and values matching the health statuses of `filter`: an equality for one status,
/// `IN` for several; `None` without a health filter. The single value is named `prefix`, each
/// of several `prefix` plus its index.
fn health_condition(
    filter: &DiscoverFilter,
    prefix: &str,
) -> Option<(String, Vec<(String, AttributeValue)>)> {
    let codes = filter.health_codes();
    if codes.is_empty() {
        return None;
    }
    let (names, condition) = if codes.len() == 1 {
        (
            vec![prefix.to_string()],
            format!("health_status = {prefix}"),
        )
    } else {
        let names: Vec<String> = (0..codes.len()).map(|i| format!("{prefix}{i}")).collect();
        let condition = format!("health_status IN ({})", names.join(", "));
        (names, condition)
    };
    Some((
        condition,
        names
            .into_iter()
            .zip(codes.into_iter().map(number))
            .collect(),
    ))
}

/// Adds the `filter.namespaces` restriction to a plan: `#ns IN (:nsf0, ...)` with the `#ns`
/// alias, nothing without a restriction. The empty restriction adds a condition no item
/// satisfies (every item has `pk`; `IN ()` is invalid): `discover` and `count` answer it before
/// planning, and the plan keeps a path that forgot to fail closed rather than drop the
/// restriction. It uses no alias, because DynamoDB rejects an alias nothing references.
fn add_namespaces_condition(
    filter: &DiscoverFilter,
    parts: &mut Vec<String>,
    values: &mut HashMap<String, AttributeValue>,
    names: &mut HashMap<String, String>,
) {
    let Some(namespaces) = &filter.namespaces else {
        return;
    };
    if namespaces.is_empty() {
        parts.push("attribute_not_exists(pk)".to_string());
        return;
    }
    let aliases: Vec<String> = (0..namespaces.len()).map(|i| format!(":nsf{i}")).collect();
    parts.push(format!("#ns IN ({})", aliases.join(", ")));
    values.extend(aliases.into_iter().zip(namespaces.iter().map(string)));
    *names = namespace_names();
}

/// Builds the scan filter: registration items only, the caller's tenant (everyone but the
/// system scope) and namespace (when it names one), then the requested filters.
pub(super) fn plan_scan(ctx: &RequestContext, filter: &DiscoverFilter) -> ScanPlan {
    let mut parts: Vec<String> = vec!["sk = :sk".to_string()];
    let mut values = HashMap::from([(":sk".to_string(), string(SORT_KEY))]);
    let mut names = HashMap::new();
    if let Some((condition, health_values)) = health_condition(filter, ":health_status") {
        parts.push(condition);
        values.extend(health_values);
    }
    add_namespaces_condition(filter, &mut parts, &mut values, &mut names);
    let mut add = |part: &str, name: &str, value: AttributeValue| {
        parts.push(part.to_string());
        values.insert(name.to_string(), value);
    };

    if !ctx.is_system_admin() {
        add(
            "tenant_id = :tenant_id",
            ":tenant_id",
            string(ctx.tenant_id()),
        );
    }
    if !ctx.namespace().is_empty() {
        add("#ns = :namespace", ":namespace", string(ctx.namespace()));
        names = namespace_names();
    }
    if let Some(object_type) = &filter.object_type {
        add(
            "object_type = :object_type",
            ":object_type",
            number(object_type.clone() as i32),
        );
    }
    if let Some(category) = &filter.object_category {
        add("object_category = :category", ":category", string(category));
    }
    if let Some(node_id) = &filter.node_id {
        add("node_id = :node_id", ":node_id", string(node_id));
    }
    if let Some(key) = &filter.grpc_address_key {
        add("grpc_address_key = :addr_key", ":addr_key", string(key));
    }
    if let Some(before) = filter.last_heartbeat_before {
        add("last_heartbeat < :hb_before", ":hb_before", number(before));
    }
    if let Some(after) = filter.last_heartbeat_after {
        add("last_heartbeat > :hb_after", ":hb_after", number(after));
    }

    ScanPlan {
        filter_expression: Some(parts.join(" AND ")),
        names,
        values,
    }
}

/// Scan filter for HEALTHY or DEGRADED registrations whose heartbeat is missing or older
/// than `cutoff` (Unix seconds). The system scope scans every tenant (the heartbeat monitor);
/// any other caller is confined to its tenant and, when it names one, its namespace.
/// `object_type` is part of the filter, so it narrows the page being read rather than a result
/// that was already cut at the limit.
pub(super) fn plan_stale(
    ctx: &RequestContext,
    cutoff: i64,
    object_type: Option<&ObjectType>,
) -> ScanPlan {
    let mut parts = vec![
        "sk = :sk".to_string(),
        "health_status IN (:h1, :h2)".to_string(),
        "(attribute_not_exists(last_heartbeat) OR last_heartbeat < :cutoff)".to_string(),
    ];
    let mut values = HashMap::from([
        (":sk".to_string(), string(SORT_KEY)),
        (
            ":h1".to_string(),
            number(HealthStatus::HealthStatusHealthy as i32),
        ),
        (
            ":h2".to_string(),
            number(HealthStatus::HealthStatusDegraded as i32),
        ),
        (":cutoff".to_string(), number(cutoff)),
    ]);
    if let Some(object_type) = object_type {
        parts.push("object_type = :object_type".to_string());
        values.insert(
            ":object_type".to_string(),
            number(object_type.clone() as i32),
        );
    }
    let mut names = HashMap::new();
    if !ctx.is_system_admin() {
        parts.push("tenant_id = :tid".to_string());
        values.insert(":tid".to_string(), string(ctx.tenant_id()));
    }
    if !ctx.namespace().is_empty() {
        parts.push("#ns = :ns".to_string());
        values.insert(":ns".to_string(), string(ctx.namespace()));
        names = namespace_names();
    }
    ScanPlan {
        filter_expression: Some(parts.join(" AND ")),
        names,
        values,
    }
}

/// GSI query.
pub(super) struct QueryPlan {
    pub index_name: &'static str,
    pub key_condition: String,
    pub filter_expression: Option<String>,
    pub names: HashMap<String, String>,
    pub values: HashMap<String, AttributeValue>,
}

/// Plans the type-index query of a caller confined to one tenant and namespace: the whole
/// partition, or the objects of one type by sort-key prefix, with the residual filters.
pub(super) fn plan_query(tenant_namespace: String, filter: &DiscoverFilter) -> QueryPlan {
    let mut values = HashMap::from([(":tn".to_string(), string(tenant_namespace))]);

    let mut key_condition = "tenant_namespace = :tn".to_string();
    if let Some(object_type) = &filter.object_type {
        key_condition.push_str(" AND begins_with(object_type_id, :tp)");
        values.insert(
            ":tp".to_string(),
            string(format!("{}#", object_type.clone() as i32)),
        );
    }

    let mut parts: Vec<String> = Vec::new();
    if let Some(category) = &filter.object_category {
        parts.push("object_category = :cat".to_string());
        values.insert(":cat".to_string(), string(category));
    }
    if let Some(node_id) = &filter.node_id {
        parts.push("node_id = :nid".to_string());
        values.insert(":nid".to_string(), string(node_id));
    }
    if let Some(key) = &filter.grpc_address_key {
        parts.push("grpc_address_key = :addr_key".to_string());
        values.insert(":addr_key".to_string(), string(key));
    }
    if let Some((condition, health_values)) = health_condition(filter, ":hs") {
        parts.push(condition);
        values.extend(health_values);
    }

    QueryPlan {
        index_name: TYPE_INDEX,
        key_condition,
        filter_expression: (!parts.is_empty()).then(|| parts.join(" AND ")),
        names: HashMap::new(),
        values,
    }
}

/// Plans the node-index query of a discover that names `node_id`.
///
/// The system scope reaches every tenant with the node alone (narrowed to its namespace when it
/// names one); any other caller is confined by the range key to its namespace, or to every
/// namespace of its tenant when it names none. The filter uses only what the index carries
/// (health, namespace, type, category); heartbeat ranges and blob fields are checked on the
/// items read back by key.
pub(super) fn plan_node_discover(
    ctx: &RequestContext,
    node_id: &str,
    filter: &DiscoverFilter,
) -> QueryPlan {
    let mut values = HashMap::from([(":nid".to_string(), string(node_id))]);
    let mut names = HashMap::new();
    let mut parts: Vec<String> = Vec::new();

    let key_condition = if ctx.is_system_admin() {
        if !ctx.namespace().is_empty() {
            parts.push("#ns = :ns".to_string());
            values.insert(":ns".to_string(), string(ctx.namespace()));
            names = namespace_names();
        }
        "node_id = :nid"
    } else if !ctx.namespace().is_empty() {
        values.insert(
            ":tn".to_string(),
            string(make_tenant_namespace(ctx.tenant_id(), ctx.namespace())),
        );
        "node_id = :nid AND tenant_namespace = :tn"
    } else {
        values.insert(
            ":tp".to_string(),
            string(tenant_scope_prefix(ctx.tenant_id())),
        );
        "node_id = :nid AND begins_with(tenant_namespace, :tp)"
    };

    if let Some(object_type) = &filter.object_type {
        parts.push("object_type = :ot".to_string());
        values.insert(":ot".to_string(), number(object_type.clone() as i32));
    }
    if let Some(category) = &filter.object_category {
        parts.push("object_category = :cat".to_string());
        values.insert(":cat".to_string(), string(category));
    }
    if let Some((condition, health_values)) = health_condition(filter, ":hs") {
        parts.push(condition);
        values.extend(health_values);
    }
    add_namespaces_condition(filter, &mut parts, &mut values, &mut names);

    QueryPlan {
        index_name: NODE_INDEX,
        key_condition: key_condition.to_string(),
        filter_expression: (!parts.is_empty()).then(|| parts.join(" AND ")),
        names,
        values,
    }
}

/// Condition under which an item may still be cascaded to DEAD: it exists, is still on the node
/// the cascade selected it by (`:nid`) and is still live (`:h1`, `:h2`, `:h4`, the statuses of
/// [`plan_node_cascade`]).
pub(super) const LIVE_ON_NODE_CONDITION: &str =
    "attribute_exists(pk) AND node_id = :nid AND health_status IN (:h1, :h2, :h4)";

/// Live objects (HEALTHY, DEGRADED, STARTING) on `node_id`.
///
/// The node index is keyed by node first, so the system scope reaches every tenant with one
/// query (narrowed to its namespace when it names one); any other caller adds its tenant and
/// namespace as the range key and stays in its scope.
pub(super) fn plan_node_cascade(ctx: &RequestContext, node_id: &str) -> QueryPlan {
    let mut values = HashMap::from([
        (":nid".to_string(), string(node_id)),
        (
            ":h1".to_string(),
            number(HealthStatus::HealthStatusHealthy as i32),
        ),
        (
            ":h2".to_string(),
            number(HealthStatus::HealthStatusDegraded as i32),
        ),
        (
            ":h4".to_string(),
            number(HealthStatus::HealthStatusStarting as i32),
        ),
    ]);
    let mut filter = "health_status IN (:h1, :h2, :h4)".to_string();
    let mut names = HashMap::new();
    let key_condition = if ctx.is_system_admin() {
        if !ctx.namespace().is_empty() {
            filter.push_str(" AND #ns = :ns");
            values.insert(":ns".to_string(), string(ctx.namespace()));
            names = namespace_names();
        }
        "node_id = :nid".to_string()
    } else {
        values.insert(
            ":tn".to_string(),
            string(make_tenant_namespace(ctx.tenant_id(), ctx.namespace())),
        );
        "node_id = :nid AND tenant_namespace = :tn".to_string()
    };
    QueryPlan {
        index_name: NODE_INDEX,
        key_condition,
        filter_expression: Some(filter),
        names,
        values,
    }
}

/// Applies `offset`/`limit` to `items` and the label/capability post-filter.
///
/// The offset counts raw items (before the post-filter), matching how the items were fetched.
/// An item without a registration blob is not a registration (a partial write of an older
/// layout) and is skipped instead of failing the whole listing.
pub(super) fn page_registrations(
    items: &[Item],
    filter: &DiscoverFilter,
    offset: usize,
    limit: usize,
) -> RepositoryResult<Vec<ObjectRegistration>> {
    let mut results = Vec::with_capacity(limit.min(items.len()));
    for item in items.iter().skip(offset) {
        if results.len() >= limit {
            break;
        }
        // The health attributes are newer than the blob, so every read overlays them.
        let Some(registration) = parse_merged_registration(item)? else {
            continue;
        };
        if filter.matches_blob_fields(&registration) {
            results.push(registration);
        }
    }
    Ok(results)
}

/// Fetch ceiling for a DynamoDB page; `offset + limit` must fit the SDK's `i32` limit.
pub(super) fn fetch_limit(offset: usize, limit: usize) -> RepositoryResult<i32> {
    i32::try_from(offset.saturating_add(limit)).map_err(|_| {
        RepositoryError::InvalidInput("offset + limit exceeds the DynamoDB page limit".to_string())
    })
}
