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

//! # PlexSpaces Process Groups
//!
//! ## Purpose
//! Distributed pub/sub and broadcast messaging for actor coordination (Erlang pg/pg2-inspired).
//! Enables named groups where actors subscribe to topics and receive broadcast messages.
//!
//! ## Architecture Context
//! Process groups integrate with PlexSpaces core components:
//! - **ActorRegistry**: Validates actor IDs, uses same KeyValueStore backend
//! - **Multi-Tenancy**: Groups scoped by tenant_id + namespace
//! - **Distributed Storage**: Group membership in KeyValueStore (Redis, PostgreSQL, etc.)
//! - **Messaging**: PublishToGroup broadcasts using Message from actor_runtime.proto
//!
//! ## Key Components
//! - [`ProcessGroupRegistry`]: Main service for group operations
//! - [`ProcessGroupError`]: Error types for group operations
//!
//! ## Use Cases
//!
//! ### Configuration Updates (Broadcast Pattern)
//! ```rust,ignore
//! use plexspaces_actor::process_groups::*;
//! use plexspaces_actor::RequestContext;
//!
//! let ctx = RequestContext::new_without_auth("tenant-1".into(), "namespace".into());
//!
//! // All actors subscribe to "config-updates" group
//! registry.join_group(&ctx, "config-updates", &actor_id, vec![]).await?;
//!
//! // Admin publishes new config
//! registry.recipients_for_publish(&ctx, "config-updates", None).await?;
//! ```
//!
//! ### Event Notification (Pub/Sub Pattern)
//! ```rust,ignore
//! // Actors interested in user events join group
//! registry.join_group(&ctx, "user-events", &actor_id, vec![]).await?;
//!
//! // When user action occurs, publish to group
//! registry.recipients_for_publish(&ctx, "user-events", None).await?;
//! ```
//!
//! ## Design Principles
//!
//! ### Proto-First
//! All data models defined in `process_groups.proto` first, Rust implements the contract.
//!
//! ### Group Membership Semantics
//! Supports multiple joins per actor, get_members (cluster-wide), and get_local_members
//! (node-local).
//!
//! ### Test-Driven Development
//! All features developed with tests first (RED → GREEN → REFACTOR).

#![warn(clippy::all)]

use crate::{ActorId, RequestContext, RequestContextExt, Service};
use plexspaces_common::ServiceNameExt;
use plexspaces_common::KeyValueStore;
use plexspaces_proto::processgroups::v1::ProcessGroup;
use prost::Message as ProstMessage;
use std::sync::Arc;
use tracing::{debug, trace, warn};

/// The error of a process group operation; defined in `plexspaces-service-traits` so the channel
/// backend can read its code (docs/detailed-design.md, "Error codes").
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
    if group_name.chars().any(|c| c.is_control() || is_invisible_char(c)) {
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

/// Process group registry for distributed pub/sub
///
/// ## Purpose
/// Implements Erlang pg/pg2-style process groups for actor coordination.
///
/// ## Architecture
/// Uses KeyValueStore backend for distributed membership tracking:
/// - Group metadata: `tenant:{tenant_id}:group:{group_name}`
/// - Membership: `tenant:{tenant_id}:group:{group_name}:member:{actor_id}`
///
/// ## Thread Safety
/// ProcessGroupRegistry is `Send + Sync`, safe to share across threads via Arc.
#[derive(Clone)]
pub struct ProcessGroupRegistry {
    /// Distributed storage backend
    storage: Arc<dyn KeyValueStore>,

    /// This node's identifier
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
    /// Create a new process group registry
    ///
    /// ## Arguments
    /// - `node_id`: Unique identifier for this node
    /// - `storage`: KeyValueStore backend for distributed storage
    ///
    /// ## Examples
    /// ```rust,ignore
    /// use plexspaces_keyvalue::sql::SqlKVStore;
    /// use plexspaces_actor::process_groups::ProcessGroupRegistry;
    ///
    /// let kv = Arc::new(SqlKVStore::new_sqlite("sqlite::memory:").await?);
    /// let registry = ProcessGroupRegistry::new("node-1", kv);
    /// ```
    pub fn new(node_id: impl Into<String>, storage: Arc<dyn KeyValueStore>) -> Self {
        Self {
            storage,
            node_id: node_id.into(),
        }
    }

    // Decision: the three key builders are fallible and check the group name themselves
    // ([`validate_group_name`]), so no operation can build a key from a name that collides with
    // the member keys of another group, whichever entry point it came through (the gRPC service,
    // the WASM host, the channel backend, the facets) and whether it reads, writes or deletes.
    // The gRPC service still validates first, only to answer with a clean `InvalidArgument`.
    // Rejected alternative: validating in each public operation (`delete_group("g:member:A")`
    // was the operation that had no check, and the next one added would have none either).

    /// Group metadata key format
    fn group_key(tenant_id: &str, group_name: &str) -> Result<String, ProcessGroupError> {
        validate_group_name(group_name)?;
        Ok(format!("tenant:{}:group:{}", tenant_id, group_name))
    }

    /// Group membership key format
    fn membership_key(
        tenant_id: &str,
        group_name: &str,
        actor_id: &ActorId,
    ) -> Result<String, ProcessGroupError> {
        validate_group_name(group_name)?;
        Ok(format!("tenant:{}:group:{}:member:{}", tenant_id, group_name, actor_id))
    }

    /// Membership prefix for listing all members
    fn membership_prefix(tenant_id: &str, group_name: &str) -> Result<String, ProcessGroupError> {
        validate_group_name(group_name)?;
        Ok(format!("tenant:{}:group:{}:member:", tenant_id, group_name))
    }

    /// Create a new process group
    ///
    /// ## Arguments
    /// - `group_name`: Unique group identifier within tenant
    /// - `tenant_id`: Tenant for multi-tenancy isolation
    /// - `namespace`: Namespace within tenant (optional)
    ///
    /// ## Returns
    /// `Ok(ProcessGroup)` on success
    ///
    /// ## Errors
    /// - `GroupAlreadyExists`: Group with this name already exists
    /// - `StorageError`: Backend storage failure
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

        // Drop span guard before await to avoid "tried to clone Id, but no span exists" panic.
        drop(_guard);
        authorize_namespaces(ctx, &[ctx.namespace()])?;

        // Check if group already exists
        if self.storage.get(ctx, &key).await?.is_some() {
            count_error(ctx, "plexspaces_process_groups_create_errors_total", "already_exists");
            warn!(%group_name, "Group already exists");
            return Err(ProcessGroupError::GroupAlreadyExists(group_name));
        }

        // Create group metadata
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

        // Store in KeyValueStore
        let value = group.encode_to_vec();
        self.storage.put(ctx, &key, value).await?;

        let duration = start.elapsed();
        count(ctx, "plexspaces_process_groups_created_total");
        if tracing::enabled!(tracing::Level::DEBUG) {
            debug!(duration_ms = duration.as_millis(), "Process group created");
        }

        Ok(group)
    }

    /// Delete a process group
    ///
    /// ## Arguments
    /// - `group_name`: Group to delete
    /// - `tenant_id`: Tenant for security validation
    ///
    /// ## Semantics
    /// - All members automatically removed
    /// - All published messages automatically removed
    /// - Idempotent (deleting non-existent group is no-op)
    ///
    /// ## Errors
    /// - `StorageError`: Backend storage failure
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

        // Delete group metadata (idempotent - no error if doesn't exist)
        self.storage.delete(ctx, &group_key).await?;

        // Delete all memberships (prefix scan - optimized batch delete)
        let membership_prefix = Self::membership_prefix(tenant_id, group_name)?;
        let keys = self.storage.list(ctx, &membership_prefix).await?;
        let member_count = keys.len();

        // Batch delete memberships (sequential for simplicity - KeyValueStore handles concurrency)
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
