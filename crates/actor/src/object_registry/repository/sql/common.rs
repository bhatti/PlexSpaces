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

//! Helpers shared by the SQLite and PostgreSQL object-registry repositories.

use crate::object_registry::repository::{RepositoryError, RepositoryResult};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::object_registry::v1::ObjectRegistration;
use prost::Message;

/// Maps a driver error to the repository storage error.
pub(super) fn storage_err(err: sqlx::Error) -> RepositoryError {
    RepositoryError::Storage(err.to_string())
}

/// Decodes the protobuf blob stored in `registration_blob`.
pub(super) fn decode_registration(blob: &[u8]) -> RepositoryResult<ObjectRegistration> {
    ObjectRegistration::decode(blob).map_err(|e| RepositoryError::Serialization(e.to_string()))
}

/// Alias column value: `None` (SQL NULL) for an empty alias so the unique index ignores it.
pub(super) fn alias_column(registration: &ObjectRegistration) -> Option<&str> {
    (!registration.alias.is_empty()).then_some(registration.alias.as_str())
}

/// Overlays the indexed `last_heartbeat` (Unix seconds) onto a decoded registration.
///
/// Heartbeats update only the indexed column, so it is newer than the blob.
pub(super) fn merge_heartbeat_seconds(registration: &mut ObjectRegistration, indexed_secs: i64) {
    let blob_secs = registration
        .last_heartbeat
        .as_ref()
        .map_or(0, |t| t.seconds);
    if blob_secs != indexed_secs {
        registration.last_heartbeat = Some(prost_types::Timestamp {
            seconds: indexed_secs,
            nanos: 0,
        });
    }
}

/// Overlays the indexed health columns onto a decoded registration.
///
/// `health_status`, `heartbeat_failure_count` and `max_heartbeat_failures` are written
/// without a blob round-trip, so they always override stale blob values.
pub(super) fn merge_indexed_columns(
    registration: &mut ObjectRegistration,
    health_status: i32,
    failure_count: i64,
    max_failures: i64,
) {
    registration.health_status = health_status;
    registration.heartbeat_failure_count = failure_count as u32;
    if max_failures > 0 {
        registration.max_heartbeat_failures = max_failures as u32;
    }
}

/// True when tenant listing must be narrowed to the caller's tenant: every scope except the
/// system scope (a tenant admin sees its own tenant only).
pub(super) fn narrows_to_tenant(ctx: &RequestContext) -> bool {
    !ctx.is_system_admin()
}

/// True when tenant listing must be narrowed to the caller's namespace.
pub(super) fn narrows_to_namespace(ctx: &RequestContext) -> bool {
    !ctx.should_skip_namespace_filter() && !ctx.namespace().is_empty()
}
