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

//! Item layout and key construction for the DynamoDB object-registry table.

use crate::object_registry::repository::{
    grpc_address_key, max_heartbeat_failures, DiscoverFilter, RepositoryError, RepositoryResult,
};
use aws_sdk_dynamodb::primitives::Blob;
use aws_sdk_dynamodb::types::AttributeValue;
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::object_registry::v1::ObjectRegistration;
use plexspaces_service_traits::{ObjectKey, StaleObservation};
use prost::Message;
use std::collections::HashMap;
use std::str::FromStr;

/// A DynamoDB item.
pub(super) type Item = HashMap<String, AttributeValue>;

/// Sort key of every registration item.
pub(super) const SORT_KEY: &str = "REG";

/// Sort key of every alias claim item.
pub(super) const ALIAS_SORT_KEY: &str = "ALIAS";

/// Scope key `{tenant byte length}.{tenant}/{namespace byte length}.{namespace}`.
///
/// The length prefixes make it injective for any characters in the names, so no two
/// `(tenant, namespace)` pairs share a key. It is also the GSI partition key
/// `tenant_namespace`.
pub(super) fn make_tenant_namespace(tenant_id: &str, namespace: &str) -> String {
    format!(
        "{}.{tenant_id}/{}.{namespace}",
        tenant_id.len(),
        namespace.len()
    )
}

/// Partition key `{scope key}/{object_type}/{object_id}`; isolates tenants by construction and
/// keeps objects of different kinds apart.
///
/// The scope key is self-delimiting and the object type is digits up to the next `/`, so the
/// object id (the unparsed remainder) may contain any characters.
pub(super) fn make_pk(
    tenant_id: &str,
    namespace: &str,
    object_type: i32,
    object_id: &str,
) -> String {
    format!(
        "{}/{object_type}/{object_id}",
        make_tenant_namespace(tenant_id, namespace)
    )
}

/// Partition key of the alias claim of `alias`: `ALIAS#{scope key}/{alias}`, so one alias per
/// tenant and namespace. Registration keys start with a digit, so the two never collide.
pub(super) fn make_alias_pk(tenant_id: &str, namespace: &str, alias: &str) -> String {
    format!(
        "ALIAS#{}/{alias}",
        make_tenant_namespace(tenant_id, namespace)
    )
}

/// GSI sort key `{object_type}#{object_id}`.
fn make_type_id(object_type: i32, object_id: &str) -> String {
    format!("{object_type}#{object_id}")
}

/// What a keyset read pages through, which decides the keys of its `ExclusiveStartKey`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PagedSource<'a> {
    /// A table scan: the table key alone.
    Table,
    /// The type index: the table key plus the index keys.
    TypeIndex,
    /// The node index of the given node: the table key plus the node and the scope.
    NodeIndex(&'a str),
}

/// Prefix shared by the scope keys of every namespace of `tenant_id` (see
/// [`make_tenant_namespace`]); the length prefix keeps one tenant's prefix from matching
/// another tenant's keys.
pub(super) fn tenant_scope_prefix(tenant_id: &str) -> String {
    format!("{}.{tenant_id}/", tenant_id.len())
}

/// Whether the base item satisfies the heartbeat range of `filter`. A missing heartbeat
/// satisfies neither bound, like the comparison in a scan filter expression.
pub(super) fn heartbeat_in_range(item: &Item, filter: &DiscoverFilter) -> bool {
    let heartbeat = number_attribute::<i64>(item, "last_heartbeat");
    let before_ok = filter
        .last_heartbeat_before
        .is_none_or(|before| heartbeat.is_some_and(|beat| beat < before));
    let after_ok = filter
        .last_heartbeat_after
        .is_none_or(|after| heartbeat.is_some_and(|beat| beat > after));
    before_ok && after_ok
}

/// `ExclusiveStartKey` that resumes after `key` in `source`.
pub(super) fn keyset_start_key(key: &ObjectKey, source: PagedSource<'_>) -> Item {
    let mut start = Item::from([
        (
            "pk".to_string(),
            string(make_pk(
                &key.tenant_id,
                &key.namespace,
                key.object_type,
                &key.object_id,
            )),
        ),
        ("sk".to_string(), string(SORT_KEY)),
    ]);
    let scope = || string(make_tenant_namespace(&key.tenant_id, &key.namespace));
    match source {
        PagedSource::Table => {}
        PagedSource::TypeIndex => {
            start.insert("tenant_namespace".to_string(), scope());
            start.insert(
                "object_type_id".to_string(),
                string(make_type_id(key.object_type, &key.object_id)),
            );
        }
        PagedSource::NodeIndex(node_id) => {
            start.insert("node_id".to_string(), string(node_id));
            start.insert("tenant_namespace".to_string(), scope());
        }
    }
    start
}

/// The table key of an item read from an index, `None` when either part is missing.
pub(super) fn table_key(item: &Item) -> Option<Item> {
    Some(Item::from([
        ("pk".to_string(), string(string_attribute(item, "pk")?)),
        ("sk".to_string(), string(string_attribute(item, "sk")?)),
    ]))
}

/// Registry key of a stored registration item, `None` when its partition key is missing or not
/// in the [`make_pk`] layout.
///
/// Read from `pk` rather than from the `tenant_id`, `namespace`, `object_type` and `object_id`
/// attributes: the table key is part of every index entry, while those attributes are not
/// projected into `type_index`, and the length prefixes make the key exactly decodable.
pub(super) fn object_key(item: &Item) -> Option<ObjectKey> {
    let (tenant_id, rest) = take_length_prefixed(string_attribute(item, "pk")?)?;
    let (namespace, rest) = take_length_prefixed(rest.strip_prefix('/')?)?;
    let (object_type, object_id) = rest.strip_prefix('/')?.split_once('/')?;
    Some(ObjectKey {
        tenant_id: tenant_id.to_string(),
        namespace: namespace.to_string(),
        object_type: object_type.parse().ok()?,
        object_id: object_id.to_string(),
    })
}

/// Splits `{byte length}.{value}{rest}` into the value and the rest.
fn take_length_prefixed(text: &str) -> Option<(&str, &str)> {
    let (length, after_dot) = text.split_once('.')?;
    let length: usize = length.parse().ok()?;
    let value = after_dot.get(..length)?;
    Some((value, &after_dot[length..]))
}

/// Whether the failure of `observed` is already counted on `item`: the heartbeat changed since
/// it was observed, or a failure of this or a later slot is stored.
pub(super) fn failure_already_recorded(item: &Item, observed: &StaleObservation) -> bool {
    number_attribute::<i64>(item, "last_heartbeat") != observed.last_heartbeat_secs
        || number_attribute::<i64>(item, "failure_slot").is_some_and(|slot| slot >= observed.slot)
}

/// Number attribute.
pub(super) fn number(value: impl ToString) -> AttributeValue {
    AttributeValue::N(value.to_string())
}

/// String attribute.
pub(super) fn string(value: impl Into<String>) -> AttributeValue {
    AttributeValue::S(value.into())
}

/// Builds the stored item for `registration` in the caller's tenant and namespace.
pub(super) fn build_item(
    ctx: &RequestContext,
    registration: &ObjectRegistration,
    now: i64,
) -> Item {
    let mut item = key_attributes(ctx, registration);
    item.extend(state_attributes(registration, now));
    for (name, value) in optional_attributes(registration) {
        if !value.is_empty() {
            item.insert(name.to_string(), string(value));
        }
    }
    item
}

/// Table keys, index keys and the scope columns of `registration`.
fn key_attributes(ctx: &RequestContext, registration: &ObjectRegistration) -> Item {
    Item::from([
        (
            "pk".to_string(),
            string(make_pk(
                ctx.tenant_id(),
                ctx.namespace(),
                registration.object_type,
                &registration.object_id,
            )),
        ),
        ("sk".to_string(), string(SORT_KEY)),
        (
            "tenant_namespace".to_string(),
            string(make_tenant_namespace(ctx.tenant_id(), ctx.namespace())),
        ),
        (
            "object_type_id".to_string(),
            string(make_type_id(
                registration.object_type,
                &registration.object_id,
            )),
        ),
        ("tenant_id".to_string(), string(ctx.tenant_id())),
        ("namespace".to_string(), string(ctx.namespace())),
        ("object_id".to_string(), string(&registration.object_id)),
        ("object_type".to_string(), number(registration.object_type)),
    ])
}

/// Health, heartbeat and timestamp attributes, plus the blob.
fn state_attributes(registration: &ObjectRegistration, now: i64) -> Item {
    let last_heartbeat = registration
        .last_heartbeat
        .as_ref()
        .map_or(now, |t| t.seconds);
    Item::from([
        (
            "grpc_address".to_string(),
            string(&registration.grpc_address),
        ),
        (
            "grpc_address_key".to_string(),
            string(&grpc_address_key(registration)),
        ),
        (
            "health_status".to_string(),
            number(registration.health_status),
        ),
        ("last_heartbeat".to_string(), number(last_heartbeat)),
        (
            "max_heartbeat_failures".to_string(),
            number(max_heartbeat_failures(registration)),
        ),
        ("heartbeat_failure_count".to_string(), number(0)),
        ("created_at".to_string(), number(now)),
        ("updated_at".to_string(), number(now)),
        (
            "registration_blob".to_string(),
            AttributeValue::B(Blob::new(registration.encode_to_vec())),
        ),
    ])
}

/// Attributes stored only when non-empty (an empty string is no useful index key).
fn optional_attributes(registration: &ObjectRegistration) -> [(&'static str, &String); 5] {
    [
        ("object_name", &registration.object_name),
        ("node_id", &registration.node_id),
        ("object_category", &registration.object_category),
        ("version", &registration.version),
        ("alias", &registration.alias),
    ]
}

/// The alias claim item that makes `owner_pk` the holder of `alias`.
pub(super) fn alias_claim_item(ctx: &RequestContext, alias: &str, owner_pk: &str) -> Item {
    Item::from([
        (
            "pk".to_string(),
            string(make_alias_pk(ctx.tenant_id(), ctx.namespace(), alias)),
        ),
        ("sk".to_string(), string(ALIAS_SORT_KEY)),
        ("owner_pk".to_string(), string(owner_pk)),
    ])
}

/// The string attribute `name` of `item`.
pub(super) fn string_attribute<'a>(item: &'a Item, name: &str) -> Option<&'a str> {
    item.get(name)
        .and_then(|v| v.as_s().ok())
        .map(String::as_str)
}

/// Decodes the registration blob of `item`.
pub(super) fn parse_registration(item: &Item) -> RepositoryResult<ObjectRegistration> {
    let blob = item
        .get("registration_blob")
        .and_then(|v| v.as_b().ok())
        .ok_or_else(|| RepositoryError::Storage("Missing registration_blob".to_string()))?;
    ObjectRegistration::decode(blob.as_ref())
        .map_err(|e| RepositoryError::Serialization(e.to_string()))
}

fn number_attribute<T: FromStr>(item: &Item, name: &str) -> Option<T> {
    item.get(name)
        .and_then(|v| v.as_n().ok())
        .and_then(|n| n.parse().ok())
}

/// Decodes `item` and overlays the health attributes, which are updated without rewriting
/// the blob. Returns `None` when the item has no registration blob.
pub(super) fn parse_merged_registration(
    item: &Item,
) -> RepositoryResult<Option<ObjectRegistration>> {
    if !item.contains_key("registration_blob") {
        return Ok(None);
    }
    let mut registration = parse_registration(item)?;
    if let Some(status) = number_attribute::<i32>(item, "health_status") {
        registration.health_status = status;
    }
    if let Some(count) = number_attribute::<u32>(item, "heartbeat_failure_count") {
        registration.heartbeat_failure_count = count;
    }
    if let Some(max) = number_attribute::<u32>(item, "max_heartbeat_failures").filter(|m| *m > 0) {
        registration.max_heartbeat_failures = max;
    }
    if let Some(seconds) = number_attribute::<i64>(item, "last_heartbeat") {
        registration.last_heartbeat = Some(prost_types::Timestamp { seconds, nanos: 0 });
    }
    Ok(Some(registration))
}
