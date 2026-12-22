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

//! Paging of the workflow storage lists: the request every list takes and the key encoding of
//! its tokens.
//!
//! Every list of [`WorkflowStorage`](super::WorkflowStorage) takes a [`CursorPageRequest`] and
//! returns a [`Page`]; an unbounded read is a defect, not a
//! feature. This module is the part of that contract both backends share: how a caller asks for
//! a page, how the storage validates the ask, and how a key is written into a token and read
//! back.
//!
//! The token codec, the page size policy, the scope check and the over-fetch rule live in
//! [`plexspaces_common::paging`] and are used unchanged (the object registry uses them too). A
//! storage defines only its own typed key. Each key carries the caller's tenant and namespace so
//! that `require_token_scope` can reject a token that was issued for another scope.
//!
//! ## Design decisions
//! - **Keyset, not offset.** A token names the last key read; the next page starts strictly
//!   after it, so rows inserted or changed around the cursor between two pages never cause a
//!   repeat or a gap. Rejected: offset paging, which skips or repeats rows when the rows before
//!   the offset change.
//! - **The storage rejects, the service clamps.** A limit of 0 or above
//!   [`MAX_PAGE_SIZE`](plexspaces_common::MAX_PAGE_SIZE) is a caller bug and fails with
//!   `InvalidDefinition`; the services clamp what a client sends before calling. Rejected:
//!   clamping in the storage too, which hides a caller that forgot to bound its read.
//! - **One error kind for a bad ask.** A bad limit, a malformed or too long token, and a token
//!   of another tenant or namespace are all `InvalidDefinition` with the shared message
//!   ("invalid page token: ..."), the closest existing kind of "invalid argument", mapped to
//!   `INVALID_ARGUMENT` by the services like the object registry does. Rejected: a new error
//!   variant (it would change the proto error enum for every client) and `PermissionDenied` for
//!   a foreign token (it would tell a caller that a token exists in another scope).
//! - **Fields are escaped, and control characters are refused.** A key is NUL-separated fields,
//!   so `%` and NUL are escaped (`%25`, `%00`) in every field; this costs nothing for real ids
//!   and is sized at three times the worst-case size (`MAX_PAGE_TOKEN_LEN`). A field that
//!   DECODES to a control character is a malformed token: ids with
//!   such a byte are refused when used, so no issued token holds one, and a forged one must not
//!   reach a backend (PostgreSQL rejects NUL in a text parameter). See `unescape_field`.
//! - **A token is bound to its SCOPE, not to its list.** It is validated per query: its shape
//!   (field count, numbers), its tenant and namespace, and on DynamoDB that its key parts fit
//!   the key condition of the query (the shard names a wanted status, the step id belongs to
//!   the execution). A token from another list of the same scope either fails that validation
//!   with the shared malformed-token error or only moves the sweep, like a forged one; it never
//!   shows data outside the caller's scope because every query is filtered by the caller's own
//!   tenant and namespace. Rejected: a list tag inside the token, which would not make a forged
//!   token any less forgeable.
//!
//! ## Examples
//! ```rust
//! use plexspaces_workflow::storage::paging::CursorPageRequest;
//!
//! let first = CursorPageRequest::first(100);
//! assert_eq!(first.limit, 100);
//! assert!(first.after.is_none());
//! // An empty token from a client is the first page
//! assert_eq!(CursorPageRequest::continuing(100, ""), first);
//! ```

use plexspaces_actor::RequestContext;
use plexspaces_common::paging::{
    self, clamp_page_size, decode_token, max_token_len, validate_storage_limit, Page,
    PageSizeError, PageTokenError, MAX_KEY_FIELD_LEN,
};

use crate::types::WorkflowError;

// `MAX_KEY_FIELD_LEN` (255 BYTES of a tenant, namespace, definition id or version, enforced by
// `require_scope` and `require_definition_part`) is the one shared definition of
// `plexspaces_common::paging`; escaping never turns one byte into more than `ESCAPE_EXPANSION`.

/// Most fields a token key has (the longest: the stale-scan token of a DynamoDB shard query,
/// and the status key of a listing: position, tenant, namespace, sort value, entity id).
const MAX_KEY_FIELDS: usize = 6;

/// Bytes one byte of a field takes at most after escaping (`%00` for NUL, `%25` for `%`).
const ESCAPE_EXPANSION: usize = 3;

/// Longest key, in bytes: [`MAX_KEY_FIELDS`] escaped fields of [`MAX_KEY_FIELD_LEN`] bytes
/// and the separators between them.
const MAX_KEY_BYTES: usize =
    MAX_KEY_FIELDS * MAX_KEY_FIELD_LEN * ESCAPE_EXPANSION + (MAX_KEY_FIELDS - 1);

/// Longest page token any workflow storage list issues or accepts. This is the `max_len` of
/// every `page_token` and `next_page_token` of `workflow.proto` and `dashboard.proto` (9193);
/// a unit test pins the number.
pub(crate) const MAX_PAGE_TOKEN_LEN: usize = max_token_len(MAX_KEY_BYTES);

/// Fields of one cursor of the DynamoDB stale scan token: shard, heartbeat, tenant, namespace,
/// execution id.
#[cfg(any(test, feature = "ddb-backend"))]
pub(crate) const STALE_CURSOR_FIELDS: usize = 5;

/// Cursors a DynamoDB stale scan token holds at most: one per shard query, that is the recovery
/// shards of the two in-flight statuses (PENDING, RUNNING).
#[cfg(any(test, feature = "ddb-backend"))]
pub(crate) const MAX_STALE_CURSORS: usize = 16;

/// Longest token of the DynamoDB stale scan (not exposed to clients, so not bound by the proto
/// `max_len`): [`MAX_STALE_CURSORS`] cursors of [`STALE_CURSOR_FIELDS`] escaped fields of
/// [`MAX_KEY_FIELD_LEN`] bytes. Decision: per-shard cursors are real keys that DynamoDB
/// returned, at the price of a larger token; a typical token is about 2 KB (16 cursors of ~60
/// bytes, hex encoded), this is the worst case. Rejected: one merged position that every shard
/// continues after (it depends on DynamoDB accepting a start key for an item that no longer
/// exists).
#[cfg(any(test, feature = "ddb-backend"))]
pub(crate) const MAX_STALE_TOKEN_LEN: usize = max_token_len(
    MAX_STALE_CURSORS
        * (STALE_CURSOR_FIELDS * MAX_KEY_FIELD_LEN * ESCAPE_EXPANSION + STALE_CURSOR_FIELDS),
);

/// What a caller asks of a list: how many items, and where to continue.
///
/// Built by the caller (a service from the client's clamped `page_size` and `page_token`, an
/// internal reader such as the resume log from a named constant). The storage validates it
/// (`Self::resolve`) and does not correct it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorPageRequest {
    /// Items to return, `1..=MAX_PAGE_SIZE`. A storage rejects 0 and anything above the maximum.
    pub limit: usize,
    /// Token of the page to continue after; `None` is the first page.
    pub after: Option<String>,
}

impl CursorPageRequest {
    /// The first page of at most `limit` items.
    pub fn first(limit: usize) -> Self {
        Self { limit, after: None }
    }

    /// The page after `token` (the `next` of the previous page); the empty token, which is how
    /// a client says "first page", gives [`Self::first`].
    pub fn continuing(limit: usize, token: &str) -> Self {
        let after = (!token.is_empty()).then(|| token.to_string());
        Self { limit, after }
    }

    /// The page a client asked for with `page_size` and `page_token`: the size clamped by the
    /// shared service policy (0 is the default size, above the maximum is the maximum), the
    /// empty token being the first page. This is the one place a service turns client input into
    /// a request; the storage then validates what it receives and does not clamp.
    ///
    /// # Errors
    /// A negative `page_size`.
    pub fn from_client(page_size: i32, page_token: &str) -> Result<Self, PageSizeError> {
        Ok(Self::continuing(clamp_page_size(page_size)?, page_token))
    }

    /// The page after `next`, or `None` when the previous page was the last.
    pub fn following(limit: usize, next: Option<String>) -> Option<Self> {
        next.map(|token| Self {
            limit,
            after: Some(token),
        })
    }

    /// Validates the request: the limit, then the token's version, length and hex. Returns the
    /// limit and the decoded key bytes (`None` for the first page); the caller splits the key
    /// into its own fields and checks their scope.
    ///
    /// # Errors
    /// `InvalidDefinition` for a limit of 0 or above the maximum, and for a token that cannot
    /// be read.
    pub(crate) fn resolve(&self) -> Result<(usize, Option<Vec<u8>>), WorkflowError> {
        self.resolve_up_to(MAX_PAGE_TOKEN_LEN)
    }

    /// [`Self::resolve`] for a list whose token may be longer than [`MAX_PAGE_TOKEN_LEN`]: the
    /// DynamoDB stale scan, which is not exposed to clients and whose token holds one cursor
    /// per shard query ([`MAX_STALE_TOKEN_LEN`]).
    pub(crate) fn resolve_up_to(
        &self,
        max_token_len: usize,
    ) -> Result<(usize, Option<Vec<u8>>), WorkflowError> {
        let limit = validate_storage_limit(self.limit).map_err(size_error)?;
        let key = match &self.after {
            None => None,
            Some(token) => decode_token(token, max_token_len).map_err(token_error)?,
        };
        Ok((limit, key))
    }
}

/// A bad limit as the error of a storage call.
fn size_error(error: PageSizeError) -> WorkflowError {
    WorkflowError::InvalidDefinition(error.to_string())
}

/// A bad token as the error of a storage call.
fn token_error(error: PageTokenError) -> WorkflowError {
    WorkflowError::InvalidDefinition(error.to_string())
}

/// The key of a token: `fields` escaped and joined for the shared codec.
pub(crate) fn encode_key(fields: &[&str]) -> Vec<u8> {
    let escaped: Vec<String> = fields.iter().map(|field| escape(field)).collect();
    let refs: Vec<&str> = escaped.iter().map(String::as_str).collect();
    paging::join_key_fields(&refs)
}

/// The `count` fields of a token key written by [`encode_key`].
///
/// # Errors
/// `InvalidDefinition` ("invalid page token: malformed") for a key of another shape.
pub(crate) fn decode_key(key: &[u8], count: usize) -> Result<Vec<String>, WorkflowError> {
    paging::split_key_fields(key, count)
        .map_err(token_error)?
        .into_iter()
        .map(unescape_field)
        .collect()
}

/// One field of a token key, unescaped and checked: a control character (NUL included) in any
/// field is a malformed token.
///
/// Decision: PostgreSQL rejects a NUL in a text parameter, which a forged token would turn into
/// an `INTERNAL` error, and no key this storage issues holds a control
/// character, because tenants, namespaces and definition ids with a byte below `#` are refused
/// when they are used, and every other field is a number, a timestamp, a status or a ULID. So the
/// shared decode refuses them BEFORE any backend sees the value. The check lives here, in the
/// workflow storage decode, and not in `plexspaces_common::paging`: the object registry's tokens
/// carry NUL-bearing keys by their wire format (`ObjectKey::to_bytes`, tracker backlog), and the
/// shared codec must not change that behaviour. Rejected: a check in each backend's query code
/// (one path forgotten is an `INTERNAL` error again).
fn unescape_field(field: &str) -> Result<String, WorkflowError> {
    let value = unescape(field).map_err(token_error)?;
    if value.chars().any(char::is_control) {
        return Err(malformed_token());
    }
    Ok(value)
}

/// All fields of a token key made of `size`-field groups (the DynamoDB stale scan token), as one
/// `Vec` per group.
///
/// # Errors
/// `InvalidDefinition` ("invalid page token: malformed") for a key whose field count is not a
/// multiple of `size`, or that is empty.
#[cfg(any(test, feature = "ddb-backend"))]
pub(crate) fn decode_key_groups(
    key: &[u8],
    size: usize,
) -> Result<Vec<Vec<String>>, WorkflowError> {
    paging::split_key_field_groups(key, size)
        .map_err(token_error)?
        .into_iter()
        .map(|group| group.into_iter().map(unescape_field).collect())
        .collect()
}

/// The fields of a token key that follow its tenant and namespace (`rest` of them), once the
/// scope of the key is checked against `ctx`. Every key of a scoped list starts with
/// `[tenant, namespace]`.
///
/// # Errors
/// `InvalidDefinition` for a key of another shape or another scope.
pub(crate) fn scoped_fields(
    ctx: &RequestContext,
    key: &[u8],
    rest: usize,
) -> Result<Vec<String>, WorkflowError> {
    let mut fields = decode_key(key, 2 + rest)?;
    require_token_scope(ctx, &fields[0], &fields[1])?;
    Ok(fields.split_off(2))
}

/// Turns a page of keyed rows into a page of items: `convert` maps a kept row to its item or
/// drops it, and `next` stays the token of the last row READ, so a dropped row still advances
/// the cursor.
pub(crate) fn map_page<T, U>(page: Page<T>, convert: impl FnMut(T) -> Option<U>) -> Page<U> {
    Page {
        items: page.items.into_iter().filter_map(convert).collect(),
        next: page.next,
    }
}

/// Fails unless the token key's tenant and namespace lie inside the scope of `ctx`.
///
/// # Errors
/// `InvalidDefinition` ("invalid page token: belongs to another tenant" or "... namespace").
pub(crate) fn require_token_scope(
    ctx: &RequestContext,
    tenant: &str,
    namespace: &str,
) -> Result<(), WorkflowError> {
    paging::check_scope(ctx, tenant, namespace).map_err(token_error)
}

/// A malformed token error, for a field that does not parse.
pub(crate) fn malformed_token() -> WorkflowError {
    token_error(PageTokenError::Malformed)
}

fn escape(field: &str) -> String {
    let mut out = String::with_capacity(field.len());
    for ch in field.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '\0' => out.push_str("%00"),
            other => out.push(other),
        }
    }
    out
}

fn unescape(field: &str) -> Result<String, PageTokenError> {
    let mut out = String::with_capacity(field.len());
    let mut rest = field;
    while let Some(at) = rest.find('%') {
        out.push_str(&rest[..at]);
        let escaped = rest.get(at + 1..at + 3).ok_or(PageTokenError::Malformed)?;
        match escaped {
            "25" => out.push('%'),
            "00" => out.push('\0'),
            _ => return Err(PageTokenError::Malformed),
        }
        rest = &rest[at + 3..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_common::paging::{encode_token, MAX_PAGE_SIZE};
    use plexspaces_common::RequestContextExt;

    fn invalid(error: WorkflowError) -> String {
        match error {
            WorkflowError::InvalidDefinition(message) => message,
            other => panic!("expected InvalidDefinition, got {other:?}"),
        }
    }

    #[test]
    fn the_token_bound_is_the_proto_max_len() {
        // workflow.proto and dashboard.proto declare `max_len = 9193` on every page token
        assert_eq!(MAX_PAGE_TOKEN_LEN, 9193);
        // `%` is the worst case that decodes: it escapes to three bytes (a NUL would too, but a
        // decoded control character is refused)
        let worst = "%".repeat(MAX_KEY_FIELD_LEN);
        let fields = vec![worst.as_str(); MAX_KEY_FIELDS];
        let key = encode_key(&fields);
        assert_eq!(key.len(), MAX_KEY_BYTES);
        let token = encode_token(&key);
        assert_eq!(token.len(), MAX_PAGE_TOKEN_LEN);
        let request = CursorPageRequest::continuing(1, &token);
        let (_, decoded) = request.resolve().unwrap();
        assert_eq!(
            decode_key(&decoded.unwrap(), MAX_KEY_FIELDS).unwrap(),
            fields
        );
    }

    #[test]
    fn keys_round_trip_every_character() {
        let fields = ["t%", "ns%", "id with %00 and \u{e9}", "last%field"];
        let key = encode_key(&fields);
        assert_eq!(decode_key(&key, 4).unwrap(), fields);
    }

    #[test]
    fn a_control_character_in_any_field_is_a_malformed_token() {
        for bad in [
            "a\0b",
            "\0",
            "tab\there",
            "new\nline",
            "bell\u{7}",
            "del\u{7f}",
        ] {
            let key = encode_key(&["tenant", bad]);
            let message = invalid(decode_key(&key, 2).unwrap_err());
            assert!(message.contains("malformed"), "{bad:?}: {message}");
            let grouped = encode_key(&["a", "b", "c", "d", bad]);
            let message = invalid(decode_key_groups(&grouped, 5).unwrap_err());
            assert!(message.contains("malformed"), "{bad:?}: {message}");
        }
        // Printable text, spaces and non-ASCII are not control characters
        let key = encode_key(&["a b", "\u{e9}\u{4e16}"]);
        assert_eq!(decode_key(&key, 2).unwrap(), ["a b", "\u{e9}\u{4e16}"]);
    }

    #[test]
    fn grouped_keys_round_trip_and_reject_a_partial_group() {
        let fields = [
            "RUNNING#1",
            "7",
            "t",
            "ns",
            "id%",
            "PENDING#0",
            "",
            "",
            "",
            "",
        ];
        let key = encode_key(&fields);
        let groups = decode_key_groups(&key, STALE_CURSOR_FIELDS).unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0], ["RUNNING#1", "7", "t", "ns", "id%"]);
        assert_eq!(groups[1][0], "PENDING#0");
        let partial = encode_key(&fields[..4]);
        assert!(
            invalid(decode_key_groups(&partial, STALE_CURSOR_FIELDS).unwrap_err())
                .contains("malformed")
        );
        assert!(invalid(decode_key_groups(&[0xff], 1).unwrap_err()).contains("malformed"));
    }

    #[test]
    fn the_stale_token_bound_holds_the_worst_case_of_sixteen_cursors() {
        let worst = "%".repeat(MAX_KEY_FIELD_LEN);
        let cursor = [worst.as_str(); STALE_CURSOR_FIELDS];
        let fields: Vec<&str> = (0..MAX_STALE_CURSORS).flat_map(|_| cursor).collect();
        let token = encode_token(&encode_key(&fields));
        assert!(
            token.len() <= MAX_STALE_TOKEN_LEN,
            "{} > {}",
            token.len(),
            MAX_STALE_TOKEN_LEN
        );
        assert!(CursorPageRequest::continuing(1, &token)
            .resolve_up_to(MAX_STALE_TOKEN_LEN)
            .is_ok());
        assert!(invalid(
            CursorPageRequest::continuing(1, &token)
                .resolve()
                .unwrap_err()
        )
        .contains("too long"));
    }

    #[test]
    fn keys_of_the_wrong_shape_are_malformed() {
        let message = invalid(decode_key(&encode_key(&["a", "b"]), 3).unwrap_err());
        assert!(message.contains("malformed"), "{message}");
        for bad in ["a%", "a%2", "a%zz", "%"] {
            let message = invalid(decode_key(bad.as_bytes(), 1).unwrap_err());
            assert!(message.contains("malformed"), "{bad}: {message}");
        }
    }

    #[test]
    fn the_limit_must_be_between_one_and_the_maximum() {
        for limit in [0, MAX_PAGE_SIZE + 1, usize::MAX] {
            let message = invalid(CursorPageRequest::first(limit).resolve().unwrap_err());
            assert!(message.contains("limit"), "{limit}: {message}");
        }
        for limit in [1, 500, MAX_PAGE_SIZE] {
            assert_eq!(
                CursorPageRequest::first(limit).resolve().unwrap(),
                (limit, None)
            );
        }
    }

    #[test]
    fn bad_tokens_are_invalid_arguments() {
        let too_long = format!("v1.{}", "0".repeat(MAX_PAGE_TOKEN_LEN));
        for (token, expected) in [
            (too_long.as_str(), "too long"),
            ("garbage", "unknown version"),
            ("v1.zz", "malformed"),
        ] {
            let message = invalid(
                CursorPageRequest::continuing(1, token)
                    .resolve()
                    .unwrap_err(),
            );
            assert!(message.contains(expected), "{token}: {message}");
        }
    }

    #[test]
    fn a_client_page_is_clamped_and_a_negative_size_is_refused() {
        use plexspaces_common::paging::DEFAULT_PAGE_SIZE;
        let cases = [
            (0, DEFAULT_PAGE_SIZE),
            (1, 1),
            (MAX_PAGE_SIZE as i32, MAX_PAGE_SIZE),
            (MAX_PAGE_SIZE as i32 + 1, MAX_PAGE_SIZE),
            (i32::MAX, MAX_PAGE_SIZE),
        ];
        for (requested, limit) in cases {
            let page = CursorPageRequest::from_client(requested, "").unwrap();
            assert_eq!(page, CursorPageRequest::first(limit), "{requested}");
            // What a service builds is always acceptable to a storage
            assert!(page.resolve().is_ok(), "{requested}");
        }
        assert_eq!(
            CursorPageRequest::from_client(-1, "").unwrap_err(),
            PageSizeError::Negative(-1)
        );
        assert_eq!(
            CursorPageRequest::from_client(5, "v1.00").unwrap(),
            CursorPageRequest {
                limit: 5,
                after: Some("v1.00".into())
            }
        );
    }

    #[test]
    fn the_empty_token_is_the_first_page_and_following_ends_with_the_last_page() {
        assert_eq!(
            CursorPageRequest::continuing(5, ""),
            CursorPageRequest::first(5)
        );
        assert_eq!(CursorPageRequest::following(5, None), None);
        assert_eq!(
            CursorPageRequest::following(5, Some("v1.00".into())),
            Some(CursorPageRequest {
                limit: 5,
                after: Some("v1.00".into())
            })
        );
    }

    #[test]
    fn a_token_of_another_scope_is_rejected_with_the_shared_message() {
        let ctx = RequestContext::new_without_auth("tenant-a".into(), "ns".into());
        assert!(require_token_scope(&ctx, "tenant-a", "ns").is_ok());
        let message = invalid(require_token_scope(&ctx, "tenant-b", "ns").unwrap_err());
        assert!(message.contains("another tenant"), "{message}");
        let message = invalid(require_token_scope(&ctx, "tenant-a", "other").unwrap_err());
        assert!(message.contains("another namespace"), "{message}");
    }
}
