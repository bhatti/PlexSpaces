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

//! Workflow storage implementations
//!
//! [`WorkflowStorage`] (`workflow_storage.rs`) is the single storage contract; consumers hold an
//! `Arc<dyn WorkflowStorage>`. Two backends implement it:
//! - SQL-based storage (SQLite/PostgreSQL) - `sql.rs`
//! - DynamoDB-based storage - `ddb.rs` (requires `ddb-backend` feature)
//!
//! `definition_codec.rs` holds the backend-neutral helpers that build and read definitions.
//! `factory.rs` chooses and opens the backend a node's `RuntimeConfig` names. `paging.rs` holds
//! the page request every list takes and the token key encoding both backends share. `merge.rs`
//! (compiled with the DynamoDB backend and for tests) merges the ordered streams of several
//! DynamoDB queries into one page.
//!
//! This module also holds what both backends must do alike, in one place so that they cannot
//! drift: the tenant-scope and definition-key validation (`require_scope`,
//! `require_definition_part`), the in-flight status rule (`is_in_flight`) and the monotonic
//! id generator (`MonotonicIds`). The shared conformance suite
//! (`crates/workflow/tests/suite/storage_scenarios.rs`) runs the same scenarios against every
//! backend.

pub mod definition_codec;
pub mod factory;
#[cfg(any(test, feature = "ddb-backend"))]
mod merge;
pub mod paging;
pub mod recovery_scope;
pub mod sql;
mod transient;
pub mod workflow_storage;

#[cfg(feature = "ddb-backend")]
pub mod ddb;

pub use paging::CursorPageRequest;
pub use recovery_scope::RecoveryScope;
pub use sql::SqlWorkflowStorage;
pub use workflow_storage::{ClaimDecision, WorkflowStorage};

use crate::types::{ExecutionStatus, WorkflowError};
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_common::paging::MAX_KEY_FIELD_LEN;

/// Keeps a listed row that converted; logs and drops one that did not, so that a single
/// unreadable row (for example a stored number the protobuf type cannot hold) does not fail
/// the whole list. Both backends use it so that lists behave alike. The log carries the row id
/// and the error code only, never the payload.
pub(crate) fn skip_unreadable<T>(
    kind: &'static str,
    id: &str,
    row: Result<T, WorkflowError>,
) -> Option<T> {
    row.map_err(|e| {
        tracing::warn!(kind, id, code = ?e.code(), "Skipping unreadable workflow row");
    })
    .ok()
}

/// The character that separates the parts of a composite key. DynamoDB builds its keys as
/// `{tenant}#{namespace}#{id}...`, so a name containing it could be read as another key; it is
/// refused in tenant, namespace, definition id and definition version on EVERY backend, so that
/// data written through one backend can always be moved to, and read through, the other.
pub(crate) const KEY_DELIMITER: char = '#';

/// Tenant and namespace of `ctx`, which every storage call must be scoped to.
///
/// An empty tenant or namespace would widen a query to every tenant or namespace (or address
/// rows that belong to none), so it is refused instead of being treated as "any". A name with
/// the key delimiter is refused too: with a `#` in either, the DynamoDB scopes `a`/`b#c` and
/// `a#b`/`c` would share the key prefix `a#b#c#` and could read each other's items, and the same
/// name must be accepted or refused alike by both backends. The one cross-tenant read, the stale
/// scan, goes through [`RecoveryScope`].
///
/// # Errors
/// `WorkflowError::PermissionDenied` if the tenant or the namespace is empty, contains `#` or is
/// longer than [`MAX_KEY_FIELD_LEN`] bytes.
pub(crate) fn require_scope(ctx: &RequestContext) -> Result<(&str, &str), WorkflowError> {
    scope_parts(ctx.tenant_id(), ctx.namespace())
}

/// Checks a `(tenant, namespace)` pair like [`require_scope`]; shared with the scan filter.
fn scope_parts<'a>(
    tenant_id: &'a str,
    namespace: &'a str,
) -> Result<(&'a str, &'a str), WorkflowError> {
    // Too long is refused like empty: a longer scope would make a stored key bigger than the
    // page token bound, and a page of it could not be continued (see `MAX_KEY_FIELD_LEN`)
    let unusable = |part: &str| {
        part.is_empty() || part.contains(KEY_DELIMITER) || part.len() > MAX_KEY_FIELD_LEN
    };
    if unusable(tenant_id) || unusable(namespace) {
        tracing::warn!(
            tenant_empty = tenant_id.is_empty(),
            namespace_empty = namespace.is_empty(),
            "Refused workflow storage call without a usable tenant scope"
        );
        return Err(WorkflowError::PermissionDenied);
    }
    Ok((tenant_id, namespace))
}

/// The `(tenant_id, namespace)` filter of a cross-tenant scan, checked like a request scope:
/// an empty part would match rows that belong to no tenant.
///
/// # Errors
/// `WorkflowError::PermissionDenied` if the filter has an empty tenant or namespace, or one
/// containing `#`.
pub(crate) fn require_filter_scope<'a>(
    only_scope: Option<(&'a str, &'a str)>,
) -> Result<Option<(&'a str, &'a str)>, WorkflowError> {
    only_scope
        .map(|(tenant_id, namespace)| scope_parts(tenant_id, namespace))
        .transpose()
}

/// Whether an execution in `status` is one the recovery scan can nominate and a takeover can
/// claim: PENDING or RUNNING. Every other status is final or not started by a node, so it is
/// never stale. Both backends use this one definition.
pub(crate) fn is_in_flight(status: &ExecutionStatus) -> bool {
    matches!(
        status,
        ExecutionStatus::ExecutionStatusPending | ExecutionStatus::ExecutionStatusRunning
    )
}

/// Whether `status` is final: the execution has ended and its status never changes again.
///
/// Decision (write fencing): the status and output writes of both backends are
/// compare-and-set on this rule. A write to an execution that is final is refused with
/// `ConcurrentUpdate`, so a resume or a zombie executor that finishes late can never turn a
/// CANCELLED (or COMPLETED, FAILED, TIMED_OUT) execution into another status or overwrite its
/// output. TIMED_OUT is final too (it sets the completion time like the other three).
/// Rejected: a new trait method for a guarded final write (the trait stays at 20 required
/// methods) and a read-then-write in the executor (not atomic).
pub(crate) fn is_final(status: &ExecutionStatus) -> bool {
    matches!(
        status,
        ExecutionStatus::ExecutionStatusCompleted
            | ExecutionStatus::ExecutionStatusFailed
            | ExecutionStatus::ExecutionStatusCancelled
            | ExecutionStatus::ExecutionStatusTimedOut
    )
}

/// The final statuses as the strings the backends store, for a status predicate. A unit test
/// ties this list to [`is_final`] over every status, so the two cannot drift.
pub(crate) const FINAL_STATUS_STRINGS: [&str; 4] =
    ["COMPLETED", "FAILED", "CANCELLED", "TIMED_OUT"];

/// The error of a stored row that cannot be read where skipping it would be wrong (the step
/// history a resume replays). Names the kind of row and its id and carries the error code
/// only, never the stored payload.
pub(crate) fn unreadable_row(kind: &str, id: &str, error: &WorkflowError) -> WorkflowError {
    WorkflowError::Storage(format!(
        "Cannot read the stored {} row '{}' (error code {:?})",
        kind,
        id,
        error.code()
    ))
}

/// The lowest byte a definition id or version may contain: 0x23 (`#`, itself refused as the key
/// delimiter), so every byte of an accepted id is above it (0x24 and up). Control characters,
/// space, `!` and `"` (all below `#`) are refused.
///
/// Decision: the DynamoDB definition order is the byte order of the sort key
/// `{id}#{version}`, the SQL order is the byte order of `(id, version)`. The two agree only if
/// the delimiter sorts below every byte an id can hold: then `a#1` sorts before `ab#1` just as
/// `a` sorts before `ab`. Refusing the bytes below the delimiter makes the orders equal BY
/// CONSTRUCTION on every backend, so there is no declared exception to document or test.
/// Rejected: keeping the exception (a listing order that depends on the backend for ids with a
/// space, `!` or `"`) and a separator byte of 0x00 (DynamoDB string keys and PostgreSQL text
/// cannot hold NUL).
pub(crate) const MIN_DEFINITION_BYTE: u8 = 0x23;

/// A definition id or version as a backend may store it: non-empty, free of the key
/// delimiter and of every byte below [`MIN_DEFINITION_BYTE`] (control characters, space, `!`,
/// `"`) and at most [`MAX_KEY_FIELD_LEN`] bytes. The allowed set is therefore: any
/// UTF-8 text whose bytes are all `>= 0x24`, which is printable ASCII from `$` up (letters,
/// digits, `-`, `_`, `.`, `:`, ...) and every non-ASCII character. An empty id or version could
/// never be addressed again, one with `#` could be read as another key, one with a byte below
/// `#` would order differently on DynamoDB than on SQL, and a longer one would make a page token
/// for its key exceed the token bound; both backends refuse them the same way, whatever call
/// carries them (save, get, list versions, delete, create execution, the definition filter of
/// a listing, and the id and version fields of a page token).
///
/// The kind decides the error: tenant and namespace failures are `PermissionDenied`
/// ([`require_scope`]); a definition id or version is part of the definition, so it is
/// `InvalidDefinition`.
///
/// # Errors
/// `WorkflowError::InvalidDefinition` naming `kind` (`"id"` or `"version"`).
pub(crate) fn require_definition_part<'a>(
    kind: &str,
    value: &'a str,
) -> Result<&'a str, WorkflowError> {
    if value.is_empty() || value.contains(KEY_DELIMITER) {
        return Err(WorkflowError::InvalidDefinition(format!(
            "Definition {} must not be empty or contain '{}'",
            kind, KEY_DELIMITER
        )));
    }
    if value.bytes().any(|byte| byte < MIN_DEFINITION_BYTE) {
        return Err(WorkflowError::InvalidDefinition(format!(
            "Definition {} must not contain control characters, spaces, '!' or '\"' (bytes below 0x{:02x})",
            kind, MIN_DEFINITION_BYTE
        )));
    }
    if value.len() > MAX_KEY_FIELD_LEN {
        return Err(WorkflowError::InvalidDefinition(format!(
            "Definition {} must not be longer than {} bytes",
            kind, MAX_KEY_FIELD_LEN
        )));
    }
    Ok(value)
}

/// Longest node id, in bytes, that a storage accepts at claim and create.
///
/// Decision: DynamoDB limits a GSI partition key value to 2048 bytes and the node
/// index key is `{tenant}#{namespace}#{node_id}`, so with a tenant and a namespace of
/// [`MAX_KEY_FIELD_LEN`] bytes each and two delimiters the node id gets what is left of
/// 2048: 1536 bytes. A longer id would fail inside DynamoDB with a validation error (an opaque
/// `Storage` error after the write was prepared); it is refused up front with a clear error on
/// EVERY backend, so a node id accepted by one is accepted by the other. Rejected: checking on
/// DynamoDB only (the same call would succeed on SQL and could not be moved).
pub(crate) const MAX_NODE_ID_LEN: usize = 1536;

// The node index key must fit the GSI partition key limit for the longest tenant and namespace
const _: () = assert!(MAX_KEY_FIELD_LEN * 2 + 2 + MAX_NODE_ID_LEN <= 2048);

/// A node id as a backend may store it: at most [`MAX_NODE_ID_LEN`] bytes.
///
/// # Errors
/// `WorkflowError::InvalidDefinition` for a longer node id.
pub(crate) fn require_node_id(node_id: &str) -> Result<&str, WorkflowError> {
    if node_id.len() > MAX_NODE_ID_LEN {
        return Err(WorkflowError::InvalidDefinition(format!(
            "Node id must not be longer than {} bytes",
            MAX_NODE_ID_LEN
        )));
    }
    Ok(node_id)
}

/// Longest retry delay of a [`ClaimDecision::Resume`]: one year in seconds. Keeps `now + delay`
/// far from overflow on every backend.
pub(crate) const MAX_RETRY_DELAY_SECS: u64 = 31_536_000;

/// Longest reason of a [`ClaimDecision::Exhausted`], in bytes: the bound the proto declares for
/// `WorkflowExecution.error`, which is where the reason is stored.
pub(crate) const MAX_FAILURE_REASON_LEN: usize = 2048;

/// Checks the parts of a claim decision both backends cannot hold: a retry delay of zero or
/// above [`MAX_RETRY_DELAY_SECS`], a reason above [`MAX_FAILURE_REASON_LEN`] bytes or with a NUL
/// byte (PostgreSQL rejects a NUL in a text parameter, so one backend would fail late with an
/// opaque `Storage` error). Refused up front and alike on every backend, before anything is
/// written.
///
/// # Errors
/// `WorkflowError::InvalidDefinition`.
pub(crate) fn require_claim_decision(decision: &ClaimDecision<'_>) -> Result<(), WorkflowError> {
    match *decision {
        ClaimDecision::Resume {
            retry_delay_secs, ..
        } if !(1..=MAX_RETRY_DELAY_SECS).contains(&retry_delay_secs) => {
            Err(WorkflowError::InvalidDefinition(format!(
                "Retry delay must be between 1 and {MAX_RETRY_DELAY_SECS} seconds"
            )))
        }
        ClaimDecision::Exhausted { reason, .. } if reason.len() > MAX_FAILURE_REASON_LEN => {
            Err(WorkflowError::InvalidDefinition(format!(
                "Failure reason must not be longer than {MAX_FAILURE_REASON_LEN} bytes"
            )))
        }
        ClaimDecision::Exhausted { reason, .. } if reason.contains('\0') => Err(
            WorkflowError::InvalidDefinition("Failure reason must not contain a NUL byte".into()),
        ),
        _ => Ok(()),
    }
}

/// Checks an id or version field (`kind`: `"id"` or `"version"`; a definition id, an execution
/// id or a step execution id) of a page token with the rule of [`require_definition_part`]; a
/// value the storage could never have issued is the shared malformed-token error, never a
/// database error (PostgreSQL rejects a NUL in a text parameter, DynamoDB a key it cannot
/// order).
///
/// # Errors
/// `WorkflowError::InvalidDefinition` ("invalid page token: malformed").
pub(crate) fn require_token_part(kind: &str, value: &str) -> Result<(), WorkflowError> {
    require_definition_part(kind, value)
        .map(|_| ())
        .map_err(|_| paging::malformed_token())
}

/// Hands out ULIDs that increase strictly within one storage instance.
///
/// A plain `Ulid::new()` is random within its millisecond, so two ids created in the same
/// millisecond can sort against creation order. Rows that are ordered by an id after a
/// one-second timestamp tie (step history, signals, the execution list) need creation order, so
/// every id that takes part in an ordering comes from here. Ids of different instances (other
/// processes sharing a database) are ordered by time only, which is all two independent writers
/// can promise. One instance per storage, held in an `Arc` so the storage stays `Clone`;
/// no global state.
pub(crate) struct MonotonicIds(std::sync::Mutex<ulid::Generator>);

impl MonotonicIds {
    /// A generator with no history.
    pub(crate) fn new() -> Self {
        Self(std::sync::Mutex::new(ulid::Generator::new()))
    }

    /// The next id as its 26-character string. On the (practically unreachable) overflow of
    /// the 80 random bits within one millisecond, or a poisoned lock, a fresh random ULID is
    /// used: still unique, only its order within the millisecond is then not guaranteed.
    pub(crate) fn next(&self) -> String {
        self.0
            .lock()
            .ok()
            .and_then(|mut generator| generator.generate().ok())
            .unwrap_or_else(ulid::Ulid::new)
            .to_string()
    }
}

#[cfg(feature = "ddb-backend")]
pub use ddb::DynamoDBWorkflowStorage;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ExecutionStatusExt;

    fn is_invalid<T: std::fmt::Debug>(result: Result<T, WorkflowError>) -> bool {
        matches!(result, Err(WorkflowError::InvalidDefinition(_)))
    }

    #[test]
    fn a_definition_part_holds_no_byte_below_the_delimiter() {
        // The allowed set: every byte from 0x24 up, non-ASCII included
        for good in [
            "a",
            "wf-1_2.3:4",
            "a$",
            "a%",
            "~",
            "\u{e9}\u{4e16}",
            "1.0.0-rc.1+build",
        ] {
            assert_eq!(
                require_definition_part("id", good).unwrap(),
                good,
                "{good:?}"
            );
        }
        // Empty, the delimiter, anything below it (control characters, space, '!', '"'), too long
        for bad in [
            "", "a#b", "a b", "a!", "a\"", "a\0", "a\t", "a\n", "\u{1f}", "\u{7}x",
        ] {
            assert!(is_invalid(require_definition_part("id", bad)), "{bad:?}");
        }
        assert!(is_invalid(require_definition_part(
            "version",
            &"v".repeat(256)
        )));
        assert!(require_definition_part("version", &"v".repeat(255)).is_ok());
        // Every single byte below the bound is refused, the bound itself ('#') too
        for byte in 0u8..=MIN_DEFINITION_BYTE {
            let value = format!("a{}b", char::from(byte));
            assert!(
                is_invalid(require_definition_part("id", &value)),
                "byte {byte:#x}"
            );
        }
    }

    #[test]
    fn the_key_order_of_ids_equals_the_order_of_the_dynamodb_sort_key() {
        // `{id}#{version}` in byte order is `(id, version)` in byte order once no id byte is
        // below '#': the property the DynamoDB definition order relies on
        let ids = ["a", "a$", "a$x", "a-", "a0", "ab", "b", "a\u{e9}"];
        let mut keys: Vec<(String, String)> = Vec::new();
        for id in ids {
            for version in ["1", "10", "2", "a"] {
                keys.push((id.to_string(), version.to_string()));
            }
        }
        let mut by_tuple = keys.clone();
        by_tuple.sort();
        let mut by_joined = keys;
        by_joined.sort_by_key(|(id, version)| format!("{id}{KEY_DELIMITER}{version}"));
        assert_eq!(by_tuple, by_joined);
    }

    #[test]
    fn the_final_status_strings_are_exactly_the_final_statuses() {
        // Every status the proto defines: `try_from` accepts exactly the defined numbers
        let mut seen = 0;
        for number in 0..64 {
            let Ok(status) = ExecutionStatus::try_from(number) else {
                continue;
            };
            seen += 1;
            assert_eq!(
                FINAL_STATUS_STRINGS.contains(&status.as_sql_str()),
                is_final(&status),
                "{status:?}"
            );
        }
        assert!(
            seen >= FINAL_STATUS_STRINGS.len(),
            "only {seen} statuses were checked"
        );
    }

    #[test]
    fn a_node_id_is_bounded_by_the_gsi_key_limit() {
        assert!(require_node_id(&"n".repeat(MAX_NODE_ID_LEN)).is_ok());
        assert!(is_invalid(require_node_id(
            &"n".repeat(MAX_NODE_ID_LEN + 1)
        )));
        // The longest node index key still fits the 2048 bytes DynamoDB allows
        let longest = MAX_KEY_FIELD_LEN * 2 + 2 + MAX_NODE_ID_LEN;
        assert!(longest <= 2048, "{longest}");
    }

    #[test]
    fn a_token_part_that_could_not_have_been_stored_is_a_malformed_token() {
        assert!(require_token_part("id", "01HXYZ").is_ok());
        for bad in ["", "a\0b", "a b", "a#b"] {
            match require_token_part("version", bad) {
                Err(WorkflowError::InvalidDefinition(message)) => {
                    assert!(message.contains("malformed"), "{bad:?}: {message}")
                }
                other => panic!("{bad:?}: {other:?}"),
            }
        }
    }
}
