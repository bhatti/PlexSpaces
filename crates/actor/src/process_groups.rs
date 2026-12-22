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

//! Process groups: named sets of actors for pub/sub and broadcast (like Erlang `pg`).
//!
//! An actor joins a group, optionally with topics. A publisher asks the registry for the
//! recipients of a message and sends to them itself. The registry only stores membership.
//!
//! How it fits:
//! - Membership lives in a `KeyValueStore`, so it is shared by every node on the same store.
//! - Groups are scoped by tenant and namespace; every call authorizes the caller's namespace.
//! - Callers: the process-groups gRPC service, the WASM host and the channel backend.
//!
//! Invariant: every storage key is built through the key builders, which validate the group
//! name (see [`validate_group_name`]). Never format a key by hand.
//!
//! Sub-modules: `membership` (join, leave, publish targets) and `queries` (lookups).
//!
//! ```rust,ignore
//! let ctx = RequestContext::new_without_auth("tenant-1".into(), "namespace".into());
//! registry.join_group(&ctx, "config-updates", &actor_id, vec![]).await?;
//! let recipients = registry.recipients_for_publish(&ctx, "config-updates", None).await?;
//! ```

#![warn(clippy::all)]

use crate::{ActorId, RequestContext, RequestContextExt, Service};
use plexspaces_common::KeyValueStore;
use plexspaces_common::ServiceNameExt;
use plexspaces_proto::processgroups::v1::ProcessGroup;
use prost::Message as ProstMessage;
use std::sync::Arc;
use tracing::{debug, trace, warn};

/// Error of a process group operation. Defined in `plexspaces-service-traits` so the channel
/// backend can read its code.
pub use plexspaces_service_traits::ProcessGroupError;

/// Longest group name, matching the `max_len` of `group_name` in the process-groups proto.
const MAX_GROUP_NAME_LEN: usize = 255;

/// Whether `c` is invisible or looks like another character in a group name: a Unicode format
/// character (general category Cf: bidirectional overrides, zero-width joiners and spaces, the
/// byte order mark, language tags), a variation selector, a Hangul filler, a combining grapheme
/// joiner, the blank braille pattern, the object replacement character, or whitespace other
/// than the plain space (the line and paragraph separators U+2028 and U+2029, the no-break
/// space, the ideographic space, ...). `char::is_control` covers only category Cc, and the
/// standard library has no category query, so the code points are listed here (Unicode 15).
///
/// Decision: a hand-kept list of ranges plus `char::is_whitespace`. Rejected alternative: a
/// general-category crate (a new dependency for one predicate). A name containing one of these
/// looks identical to a name without it in logs and dashboards, so two groups could not be
/// told apart by an operator. The table is pinned by a test next to the other group-name tests.
pub(crate) fn is_invisible_char(c: char) -> bool {
    (c.is_whitespace() && c != ' ')
        || matches!(
            c as u32,
            0x00AD
                | 0x034F
                | 0x0600..=0x0605
                | 0x061C
                | 0x06DD
                | 0x070F
                | 0x0890..=0x0891
                | 0x08E2
                | 0x115F..=0x1160
                | 0x17B4..=0x17B5
                | 0x180B..=0x180E
                | 0x200B..=0x200F
                | 0x202A..=0x202E
                | 0x2060..=0x2064
                | 0x2066..=0x206F
                | 0x2800
                | 0x3164
                | 0xFE00..=0xFE0F
                | 0xFEFF
                | 0xFFA0
                | 0xFFF9..=0xFFFC
                | 0x110BD
                | 0x110CD
                | 0x13430..=0x1343F
                | 0x1BCA0..=0x1BCA3
                | 0x1D173..=0x1D17A
                | 0xE0001
                | 0xE0020..=0xE007F
                | 0xE0100..=0xE01EF
        )
}

/// Checks that `group_name` can be part of a storage key.
///
/// Decision: a name is 1 to 255 characters (the proto bound), contains no control character,
/// no invisible character (see `is_invisible_char`), no whitespace other than a plain space, and
/// has no `:member` segment (the substring `:member:`, or the name ending in `:member`). Keys
/// are `tenant:{t}:group:{name}[:member:{id}]`, so only a name with a `:member` segment can collide
/// with a member key of another group, or with the member prefix of a shorter group, inside the
/// same tenant and namespace (the store is scoped by both, so nothing collides across them). A
/// `:` anywhere else is harmless and is the usual way to namespace a group (`channel:{id}`,
/// `user-session:{id}`), which deployed guests rely on. A control or format character cannot be
/// logged or displayed safely. Rejected alternatives: refusing every `:` (breaks those guests
/// without preventing anything the narrower rule does not); the pattern `^[a-z][a-z0-9_-]*$`
/// (names with other printable characters exist in deployed registries); escaping the separator
/// in the key (changes every stored key).
///
/// The rule is applied by the registry's key builders, so every operation on every entry point
/// obeys it; the gRPC service calls it first only for a clean `InvalidArgument`.
///
/// # Errors
/// `InvalidGroupName` naming the violated rule (never echoing the name).
pub fn validate_group_name(group_name: &str) -> Result<(), ProcessGroupError> {
    if group_name.is_empty() || group_name.chars().count() > MAX_GROUP_NAME_LEN {
        return Err(ProcessGroupError::InvalidGroupName(
            "length must be 1 to 255 characters".into(),
        ));
    }
    if group_name
        .chars()
        .any(|c| c.is_control() || is_invisible_char(c))
    {
        return Err(ProcessGroupError::InvalidGroupName(
            "must not contain control or invisible characters or whitespace other than a plain \
             space"
                .into(),
        ));
    }
    if group_name.contains(":member:") || group_name.ends_with(":member") {
        return Err(ProcessGroupError::InvalidGroupName(
            "must not contain a ':member' segment".into(),
        ));
    }
    Ok(())
}

/// Stores process group membership in a `KeyValueStore`.
///
/// Keys: group `tenant:{tenant_id}:group:{group_name}`, member
/// `tenant:{tenant_id}:group:{group_name}:member:{actor_id}`. Cheap to clone and safe to share.
#[derive(Clone)]
pub struct ProcessGroupRegistry {
    /// Shared store; all nodes see the same membership.
    storage: Arc<dyn KeyValueStore>,

    /// Id of this node.
    node_id: String,
}

impl Service for ProcessGroupRegistry {
    fn service_name(&self) -> String {
        crate::ServiceName::ServiceNameProcessGroupRegistry
            .as_str()
            .to_string()
    }
}

impl ProcessGroupRegistry {
    /// Creates a registry for node `node_id` that keeps membership in `storage`.
    pub fn new(node_id: impl Into<String>, storage: Arc<dyn KeyValueStore>) -> Self {
        Self {
            storage,
            node_id: node_id.into(),
        }
    }

    // Decision: the three key builders validate the group name themselves, so no entry point
    // (gRPC, WASM host, channel backend, facets) can build a key that collides with another
    // group's member keys. The gRPC service validates first only to return a clean
    // `InvalidArgument`. Rejected: validating in each public operation (the next one added
    // could forget it).

    /// Key of the group record.
    fn group_key(tenant_id: &str, group_name: &str) -> Result<String, ProcessGroupError> {
        validate_group_name(group_name)?;
        Ok(format!("tenant:{}:group:{}", tenant_id, group_name))
    }

    /// Key of one member record.
    fn membership_key(
        tenant_id: &str,
        group_name: &str,
        actor_id: &ActorId,
    ) -> Result<String, ProcessGroupError> {
        validate_group_name(group_name)?;
        Ok(format!(
            "tenant:{}:group:{}:member:{}",
            tenant_id, group_name, actor_id
        ))
    }

    /// Key prefix shared by all member records of a group.
    fn membership_prefix(tenant_id: &str, group_name: &str) -> Result<String, ProcessGroupError> {
        validate_group_name(group_name)?;
        Ok(format!("tenant:{}:group:{}:member:", tenant_id, group_name))
    }

    /// Creates an empty group in the tenant and namespace of `ctx`.
    ///
    /// # Errors
    /// `GroupAlreadyExists` if the name is taken; `StorageError` on backend failure.
    pub async fn create_group(
        &self,
        ctx: &RequestContext,
        group_name: impl Into<String>,
    ) -> Result<ProcessGroup, ProcessGroupError> {
        let start = std::time::Instant::now();
        let group_name = group_name.into();
        let tenant_id = ctx.tenant_id().to_string();
        let namespace = ctx.namespace().to_string();
        let span = tracing::span!(
            tracing::Level::DEBUG,
            "process_group.create",
            group_name = %group_name,
            tenant_id = %tenant_id
        );
        let _guard = span.enter();
        if tracing::enabled!(tracing::Level::TRACE) {
            trace!("Creating process group");
        }

        let key = Self::group_key(&tenant_id, &group_name)?;

        // The span guard must be dropped before the first await, or tracing can panic.
        drop(_guard);
        authorize_namespaces(ctx, &[ctx.namespace()])?;

        if self.storage.get(ctx, &key).await?.is_some() {
            count_error(
                ctx,
                "plexspaces_process_groups_create_errors_total",
                "already_exists",
            );
            warn!(%group_name, "Group already exists");
            return Err(ProcessGroupError::GroupAlreadyExists(group_name));
        }

        let now = chrono::Utc::now();
        let group = ProcessGroup {
            group_name: group_name.clone(),
            tenant_id: tenant_id.clone(),
            namespace: namespace.clone(),
            member_ids: vec![],
            member_count: 0,
            metadata: None,
            created_at: Some(prost_types::Timestamp {
                seconds: now.timestamp(),
                nanos: now.timestamp_subsec_nanos() as i32,
            }),
        };

        let value = group.encode_to_vec();
        self.storage.put(ctx, &key, value).await?;

        let duration = start.elapsed();
        count(ctx, "plexspaces_process_groups_created_total");
        if tracing::enabled!(tracing::Level::DEBUG) {
            debug!(duration_ms = duration.as_millis(), "Process group created");
        }

        Ok(group)
    }

    /// Deletes the group and all its member records. Deleting a missing group is a no-op.
    ///
    /// # Errors
    /// `StorageError` on backend failure.
    pub async fn delete_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
    ) -> Result<(), ProcessGroupError> {
        let start = std::time::Instant::now();
        let tenant_id = ctx.tenant_id();
        let _span = tracing::span!(
            tracing::Level::DEBUG,
            "process_group.delete",
            group_name = %group_name,
            tenant_id = %tenant_id
        );
        if tracing::enabled!(tracing::Level::TRACE) {
            trace!("Deleting process group");
        }

        authorize_namespaces(ctx, &[ctx.namespace()])?;

        let group_key = Self::group_key(tenant_id, group_name)?;

        self.storage.delete(ctx, &group_key).await?;

        let membership_prefix = Self::membership_prefix(tenant_id, group_name)?;
        let keys = self.storage.list(ctx, &membership_prefix).await?;
        let member_count = keys.len();

        for key in keys {
            self.storage.delete(ctx, &key).await?;
        }

        let duration = start.elapsed();
        count(ctx, "plexspaces_process_groups_deleted_total");
        if tracing::enabled!(tracing::Level::DEBUG) {
            debug!(
                duration_ms = duration.as_millis(),
                members_deleted = member_count,
                "Process group deleted"
            );
        }

        Ok(())
    }
}

/// Adds `topics` to a member's subscriptions (union); no topics leaves them unchanged, which
/// for a member with none means "all topics".
pub(crate) fn merge_topics(existing: &mut Vec<String>, topics: Vec<String>) {
    if topics.is_empty() {
        return;
    }
    let mut merged: std::collections::HashSet<String> = existing.iter().cloned().collect();
    merged.extend(topics);
    *existing = merged.into_iter().collect();
}

mod membership;
mod queries;

/// Authorizes the namespaces an operation touches against the caller's grant: the context's own
/// and, for membership changes, that of the member actor.
///
/// Decision: the registry works on the caller's own context (it is never rebuilt with
/// `new_without_auth`, which is unrestricted), so a restricted in-process caller stays
/// restricted, and a member of another namespace is refused like a group of another namespace.
/// The message never lists the grant. Rejected alternative: checking only at the gRPC edge (the
/// registry is also reached in process, by the WASM host).
///
/// # Errors
/// `PermissionDenied` when the grant covers none of `namespaces`.
fn authorize_namespaces(
    ctx: &RequestContext,
    namespaces: &[&str],
) -> Result<(), ProcessGroupError> {
    namespaces.iter().try_for_each(|namespace| {
        ctx.authorize_namespace(namespace)
            .map_err(|e| ProcessGroupError::PermissionDenied(e.to_string()))
    })
}

/// Counts one occurrence of the process-group series `name` for the tenant and namespace of `ctx`.
pub(crate) fn count(ctx: &RequestContext, name: &'static str) {
    metrics::counter!(name,
        "tenant_id" => ctx.tenant_id().to_string(),
        "namespace" => ctx.namespace().to_string()
    )
    .increment(1);
}

/// Counts one failure of the process-group series `name`; `reason` is a closed cause.
pub(crate) fn count_error(ctx: &RequestContext, name: &'static str, reason: &'static str) {
    metrics::counter!(name,
        "tenant_id" => ctx.tenant_id().to_string(),
        "namespace" => ctx.namespace().to_string(),
        "reason" => reason
    )
    .increment(1);
}

#[cfg(test)]
mod tests;
