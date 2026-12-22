// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Keyset paging shared by every storage list and service list call.
//!
//! # Purpose
//! One definition of the page size policy, the opaque page token and the over-fetch rule, so
//! the object registry, the workflow storages and the dashboards page the same way and a fix
//! lands once.
//!
//! # Architecture Context
//! Each storage defines only its own typed key and encodes it to bytes ([`join_key_fields`]
//! for the usual tuple of strings). This module turns those bytes into a token and back,
//! checks the token against the caller's scope, and builds a [`Page`] from a `limit + 1` read.
//! Callers page by key (keyset), never by offset: an offset skips or repeats rows when rows
//! before it change between pages.
//!
//! # Contract
//! - A service clamps what a client sends ([`clamp_page_size`]); a storage rejects what it
//!   cannot serve ([`validate_storage_limit`]). Rejected alternative: clamping in storage as
//!   well, which hides a caller that forgot to bound its read.
//! - A page is read with [`overfetch_limit`] rows; [`Page::from_overfetch`] keeps `limit` of
//!   them and sets `next` from the last kept row. The extra row answers "is there more" without
//!   a count query.
//! - A short page does not mean the end, only an absent `next` does: a backend may filter after
//!   reading (DynamoDB) and return fewer rows than asked while more remain.
//! - The empty token is the first page.
//!
//! # Security
//! A token is an unsigned position marker, not a credential: anyone can write one for any key.
//! That is safe because a token never selects what a caller may see; every query is filtered by
//! the caller's own tenant and namespace. [`check_scope`] rejects a token whose key names another
//! tenant or namespace so a token handed to the wrong caller fails loudly. Decision: the scope
//! is read from the decoded key by the storage (every key carries its tenant and namespace)
//! rather than wrapped around the key by the codec, which keeps the registry token bytes
//! unchanged. Rejected alternative: HMAC-signed tokens, which need a key distributed to every
//! node and still would not change what a caller can see. The hex encoding is not encryption.
//!
//! # Examples
//! ```rust
//! use plexspaces_common::paging::{
//!     decode_token, encode_token, join_key_fields, overfetch_limit, split_key_fields, Page,
//! };
//!
//! let limit = 2;
//! // A storage reads `overfetch_limit(limit)` rows after the decoded key ...
//! let fetched = vec!["a", "b", "c"];
//! assert_eq!(fetched.len(), overfetch_limit(limit));
//! // ... and builds the page; `next` encodes the key of the last kept row.
//! let page = Page::from_overfetch(fetched, limit, |id| join_key_fields(&["t", "ns", id]));
//! assert_eq!(page.items, vec!["a", "b"]);
//! let key = decode_token(&page.next.unwrap(), 1024).unwrap().unwrap();
//! assert_eq!(split_key_fields(&key, 3).unwrap(), ["t", "ns", "b"]);
//! ```

use crate::{RequestContext, RequestContextExt};

/// Largest page any list call serves.
pub const MAX_PAGE_SIZE: usize = 1000;

/// Page size when the caller names none.
pub const DEFAULT_PAGE_SIZE: usize = 100;

/// Longest value, in BYTES (UTF-8), of a tenant, namespace, object or definition id that a
/// storage keyed by tokens accepts, and that a token key is sized for. Decision: 255 bytes, the
/// usual identifier limit, defined once here for every storage that pages (the object registry
/// and the workflow storage): a longer value is refused when it is saved or used, so a token
/// for any stored key fits the storage's token bound (a stored value longer than the bound would
/// make a valid page impossible to continue).
pub const MAX_KEY_FIELD_LEN: usize = 255;

/// Version prefix of the token encoding; a change of encoding bumps it so old tokens fail with
/// [`PageTokenError::UnknownVersion`] instead of decoding to a wrong key.
const TOKEN_PREFIX: &str = "v1.";

/// Separator of key fields inside an encoded key. A tenant, namespace or enum number never
/// contains it; only the last field may.
const FIELD_SEPARATOR: char = '\0';

/// A token the caller cannot use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PageTokenError {
    /// Longer than the storage's maximum token.
    #[error("invalid page token: too long")]
    TooLong,
    /// Not issued by this version of the encoding.
    #[error("invalid page token: unknown version")]
    UnknownVersion,
    /// Not hex, not UTF-8, or not the key shape the storage expects.
    #[error("invalid page token: malformed")]
    Malformed,
    /// Names a tenant other than the caller's.
    #[error("invalid page token: belongs to another tenant")]
    WrongTenant,
    /// Names a namespace other than the caller's.
    #[error("invalid page token: belongs to another namespace")]
    WrongNamespace,
}

/// A page size that cannot be served as asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PageSizeError {
    /// A client sent a negative `page_size`.
    #[error("page size must not be negative (got {0})")]
    Negative(i32),
    /// A client sent a negative `offset`.
    #[error("page offset must not be negative (got {0})")]
    NegativeOffset(i32),
    /// A storage was asked for zero rows.
    #[error("page limit must be at least 1")]
    Zero,
    /// A storage was asked for more than [`MAX_PAGE_SIZE`] rows.
    #[error("page limit {0} is above the maximum {MAX_PAGE_SIZE}")]
    AboveMax(usize),
}

/// Page size a service serves for a client-supplied `page_size`: 0 (unset) is
/// [`DEFAULT_PAGE_SIZE`], above [`MAX_PAGE_SIZE`] is clamped to it, negative is an error.
pub fn clamp_page_size(requested: i32) -> Result<usize, PageSizeError> {
    match requested {
        size if size < 0 => Err(PageSizeError::Negative(size)),
        0 => Ok(DEFAULT_PAGE_SIZE),
        size => Ok((size as usize).min(MAX_PAGE_SIZE)),
    }
}

/// The `(offset, limit)` of an offset/limit list request: the limit follows [`clamp_page_size`]
/// and a negative offset is an error. The one rule behind every offset-paged list; callers keep
/// only the mapping of the error to their own status.
pub fn page_window(offset: i32, limit: i32) -> Result<(usize, usize), PageSizeError> {
    if offset < 0 {
        return Err(PageSizeError::NegativeOffset(offset));
    }
    Ok((offset as usize, clamp_page_size(limit)?))
}

/// Page size for an optional client value (an HTTP query parameter or an optional proto field):
/// unset or 0 is [`DEFAULT_PAGE_SIZE`], above [`MAX_PAGE_SIZE`] is capped, negative is an error.
/// The one rule of every list endpoint; see [`clamp_page_size`].
pub fn requested_page_size(requested: Option<i32>) -> Result<usize, PageSizeError> {
    clamp_page_size(requested.unwrap_or(0))
}

/// Limit a storage accepts: `1..=`[`MAX_PAGE_SIZE`]. A service has already clamped client
/// input, so anything else is a caller bug and fails instead of being corrected.
pub fn validate_storage_limit(limit: usize) -> Result<usize, PageSizeError> {
    match limit {
        0 => Err(PageSizeError::Zero),
        limit if limit > MAX_PAGE_SIZE => Err(PageSizeError::AboveMax(limit)),
        limit => Ok(limit),
    }
}

/// Rows to read for a page of `limit`: one more, to learn whether another page exists.
/// Saturating: `usize::MAX` does not overflow (a storage rejects such a limit through
/// [`validate_storage_limit`] before it reads, but this function must never panic or wrap).
pub const fn overfetch_limit(limit: usize) -> usize {
    limit.saturating_add(1)
}

/// Longest token a key of at most `max_key_bytes` encoded bytes produces.
pub const fn max_token_len(max_key_bytes: usize) -> usize {
    TOKEN_PREFIX.len() + 2 * max_key_bytes
}

/// Opaque token for an encoded key: the version prefix and the hex of `key`.
pub fn encode_token(key: &[u8]) -> String {
    let mut token = String::with_capacity(TOKEN_PREFIX.len() + key.len() * 2);
    token.push_str(TOKEN_PREFIX);
    for byte in key {
        token.push(char::from_digit(u32::from(byte >> 4), 16).unwrap_or('0'));
        token.push(char::from_digit(u32::from(byte & 0xf), 16).unwrap_or('0'));
    }
    token
}

/// The key bytes a token names; `None` for the empty token, which is the first page.
/// `max_len` is the storage's [`max_token_len`].
pub fn decode_token(token: &str, max_len: usize) -> Result<Option<Vec<u8>>, PageTokenError> {
    if token.is_empty() {
        return Ok(None);
    }
    if token.len() > max_len {
        return Err(PageTokenError::TooLong);
    }
    let hex = token
        .strip_prefix(TOKEN_PREFIX)
        .ok_or(PageTokenError::UnknownVersion)?;
    let digits = hex.as_bytes();
    if digits.len() % 2 != 0 {
        return Err(PageTokenError::Malformed);
    }
    let mut key = Vec::with_capacity(digits.len() / 2);
    for pair in digits.chunks_exact(2) {
        let high = (pair[0] as char)
            .to_digit(16)
            .ok_or(PageTokenError::Malformed)?;
        let low = (pair[1] as char)
            .to_digit(16)
            .ok_or(PageTokenError::Malformed)?;
        key.push((high * 16 + low) as u8);
    }
    Ok(Some(key))
}

/// Encodes a key made of string fields; the last may contain any character, the others must
/// not contain NUL.
pub fn join_key_fields(fields: &[&str]) -> Vec<u8> {
    let mut separator = [0u8; 4];
    fields
        .join(FIELD_SEPARATOR.encode_utf8(&mut separator))
        .into_bytes()
}

/// Splits a key encoded by [`join_key_fields`] into exactly `count` fields.
pub fn split_key_fields(key: &[u8], count: usize) -> Result<Vec<&str>, PageTokenError> {
    let key = std::str::from_utf8(key).map_err(|_| PageTokenError::Malformed)?;
    let fields: Vec<&str> = key.splitn(count, FIELD_SEPARATOR).collect();
    if fields.len() == count {
        Ok(fields)
    } else {
        Err(PageTokenError::Malformed)
    }
}

/// Splits a key made of whole groups of `size` fields, all separated by the field separator,
/// into those groups. Unlike [`split_key_fields`] no field may contain the separator (the
/// storage escapes it), so every separator splits.
///
/// # Errors
/// `Malformed` for a key that is not UTF-8, whose field count is not a multiple of `size`, or
/// a `size` of 0.
pub fn split_key_field_groups(key: &[u8], size: usize) -> Result<Vec<Vec<&str>>, PageTokenError> {
    let key = std::str::from_utf8(key).map_err(|_| PageTokenError::Malformed)?;
    let fields: Vec<&str> = key.split(FIELD_SEPARATOR).collect();
    if size == 0 || fields.len() % size != 0 {
        return Err(PageTokenError::Malformed);
    }
    Ok(fields.chunks(size).map(<[&str]>::to_vec).collect())
}

/// Fails closed unless a token's key, naming `tenant` and `namespace`, lies inside the scope of
/// `ctx`.
///
/// Every query is scoped by the context regardless, so a foreign token could never widen the
/// result; rejecting it surfaces a token handed to the wrong caller. The system scope accepts
/// any tenant; a context with a namespace accepts only that namespace.
pub fn check_scope(
    ctx: &RequestContext,
    tenant: &str,
    namespace: &str,
) -> Result<(), PageTokenError> {
    if !ctx.is_system_admin() && tenant != ctx.tenant_id() {
        return Err(PageTokenError::WrongTenant);
    }
    if !ctx.namespace().is_empty() && namespace != ctx.namespace() {
        return Err(PageTokenError::WrongNamespace);
    }
    Ok(())
}

/// One page of a keyset list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page<T> {
    /// At most `limit` items, in key order.
    pub items: Vec<T>,
    /// Token of the next page; `None` only when no further item exists.
    pub next: Option<String>,
}

impl<T> Page<T> {
    /// Builds the page from `fetched`, read with [`overfetch_limit`]`(limit)`: keeps `limit`
    /// items and, when one more was read, sets `next` to the token of `key_of(last kept item)`.
    /// `limit` must be at least 1 (see [`validate_storage_limit`]).
    pub fn from_overfetch(
        mut fetched: Vec<T>,
        limit: usize,
        key_of: impl Fn(&T) -> Vec<u8>,
    ) -> Self {
        let has_more = fetched.len() > limit;
        fetched.truncate(limit);
        let next = match fetched.last() {
            Some(last) if has_more => Some(encode_token(&key_of(last))),
            _ => None,
        };
        Self {
            items: fetched,
            next,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX: usize = max_token_len(1024);

    fn round_trip(key: &[u8]) -> Vec<u8> {
        decode_token(&encode_token(key), MAX).unwrap().unwrap()
    }

    #[test]
    fn round_trips_each_key_shape() {
        // Registry shape: number, tenant, namespace, free-form id.
        let registry = join_key_fields(&["1", "t", "ns", "id with \0 and \u{e9}"]);
        assert_eq!(round_trip(&registry), registry);
        assert_eq!(
            split_key_fields(&registry, 4).unwrap(),
            ["1", "t", "ns", "id with \0 and \u{e9}"]
        );
        // Single field, scope-first tuple, and the empty key.
        let single = join_key_fields(&["only"]);
        assert_eq!(split_key_fields(&round_trip(&single), 1).unwrap(), ["only"]);
        let tuple = join_key_fields(&["1700000000", "t", "ns", "exec-1"]);
        assert_eq!(
            split_key_fields(&round_trip(&tuple), 4).unwrap()[3],
            "exec-1"
        );
        assert_eq!(round_trip(&[]), Vec::<u8>::new());
        assert_eq!(encode_token(&[]), "v1.");
    }

    #[test]
    fn empty_token_is_the_first_page() {
        assert_eq!(decode_token("", MAX), Ok(None));
    }

    #[test]
    fn token_at_the_bound_decodes_and_one_past_is_too_long() {
        let at_bound = encode_token(&[7u8; 1024]);
        assert_eq!(at_bound.len(), MAX);
        assert!(decode_token(&at_bound, MAX).is_ok());
        let past = encode_token(&[7u8; 1025]);
        assert_eq!(decode_token(&past, MAX), Err(PageTokenError::TooLong));
    }

    #[test]
    fn bad_version_and_bad_hex_are_rejected() {
        for token in ["garbage", "v2.00", "V1.00"] {
            assert_eq!(
                decode_token(token, MAX),
                Err(PageTokenError::UnknownVersion),
                "{token}"
            );
        }
        for token in ["v1.zz", "v1.0", "v1.0g", "v1.\u{e9}\u{e9}"] {
            assert_eq!(
                decode_token(token, MAX),
                Err(PageTokenError::Malformed),
                "{token}"
            );
        }
    }

    #[test]
    fn key_with_wrong_shape_is_malformed() {
        assert_eq!(split_key_fields(b"a\0b", 3), Err(PageTokenError::Malformed));
        assert_eq!(
            split_key_fields(&[0xff, 0xfe], 1),
            Err(PageTokenError::Malformed)
        );
    }

    #[test]
    fn groups_split_on_every_separator_and_must_be_whole() {
        let key = join_key_fields(&["a", "b", "c", "d"]);
        assert_eq!(
            split_key_field_groups(&key, 2).unwrap(),
            vec![vec!["a", "b"], vec!["c", "d"]]
        );
        assert_eq!(
            split_key_field_groups(&key, 4).unwrap(),
            vec![vec!["a", "b", "c", "d"]]
        );
        assert_eq!(
            split_key_field_groups(&key, 3),
            Err(PageTokenError::Malformed)
        );
        assert_eq!(
            split_key_field_groups(&key, 0),
            Err(PageTokenError::Malformed)
        );
        assert_eq!(
            split_key_field_groups(&[0xff, 0xfe], 1),
            Err(PageTokenError::Malformed)
        );
        // The empty key is one empty field: a whole group only of size 1
        assert_eq!(split_key_field_groups(b"", 1).unwrap(), vec![vec![""]]);
        assert_eq!(
            split_key_field_groups(b"", 2),
            Err(PageTokenError::Malformed)
        );
    }

    #[test]
    fn the_key_field_bound_is_the_usual_identifier_limit() {
        assert_eq!(MAX_KEY_FIELD_LEN, 255);
    }

    #[test]
    fn scope_mismatch_names_tenant_or_namespace() {
        let own = RequestContext::new_without_auth("tenant-a".into(), "ns".into());
        let other_tenant = RequestContext::new_without_auth("tenant-b".into(), "ns".into());
        let other_ns = RequestContext::new_without_auth("tenant-a".into(), "other".into());
        let any_ns = RequestContext::new_without_auth("tenant-a".into(), String::new());
        assert_eq!(check_scope(&own, "tenant-a", "ns"), Ok(()));
        assert_eq!(check_scope(&any_ns, "tenant-a", "ns"), Ok(()));
        assert_eq!(
            check_scope(&other_tenant, "tenant-a", "ns"),
            Err(PageTokenError::WrongTenant)
        );
        assert_eq!(
            check_scope(&other_ns, "tenant-a", "ns"),
            Err(PageTokenError::WrongNamespace)
        );
        assert_eq!(
            check_scope(&RequestContext::system_admin(), "tenant-a", "ns"),
            Ok(())
        );
    }

    #[test]
    fn service_clamp_table() {
        let cases = [
            (0, Ok(DEFAULT_PAGE_SIZE)),
            (DEFAULT_PAGE_SIZE as i32, Ok(DEFAULT_PAGE_SIZE)),
            (1, Ok(1)),
            (MAX_PAGE_SIZE as i32, Ok(MAX_PAGE_SIZE)),
            (MAX_PAGE_SIZE as i32 + 1, Ok(MAX_PAGE_SIZE)),
            (i32::MAX, Ok(MAX_PAGE_SIZE)),
            (-1, Err(PageSizeError::Negative(-1))),
            (i32::MIN, Err(PageSizeError::Negative(i32::MIN))),
        ];
        for (requested, expected) in cases {
            assert_eq!(clamp_page_size(requested), expected, "{requested}");
        }
        assert!(PageSizeError::Negative(-1)
            .to_string()
            .contains("page size must not be negative"));
    }

    #[test]
    fn page_window_follows_the_clamp_and_refuses_a_negative_offset_or_limit() {
        assert_eq!(page_window(0, 0), Ok((0, DEFAULT_PAGE_SIZE)));
        assert_eq!(page_window(5, 7), Ok((5, 7)));
        assert_eq!(
            page_window(0, MAX_PAGE_SIZE as i32 + 1),
            Ok((0, MAX_PAGE_SIZE))
        );
        assert_eq!(page_window(-3, 0), Err(PageSizeError::NegativeOffset(-3)));
        assert_eq!(page_window(0, -1), Err(PageSizeError::Negative(-1)));
    }

    #[test]
    fn requested_page_size_treats_unset_like_zero_and_follows_the_clamp() {
        assert_eq!(requested_page_size(None), Ok(DEFAULT_PAGE_SIZE));
        assert_eq!(requested_page_size(Some(0)), Ok(DEFAULT_PAGE_SIZE));
        assert_eq!(requested_page_size(Some(7)), Ok(7));
        assert_eq!(
            requested_page_size(Some(MAX_PAGE_SIZE as i32 + 1)),
            Ok(MAX_PAGE_SIZE)
        );
        assert_eq!(
            requested_page_size(Some(-3)),
            Err(PageSizeError::Negative(-3))
        );
    }

    #[test]
    fn storage_limit_table() {
        assert_eq!(validate_storage_limit(0), Err(PageSizeError::Zero));
        assert_eq!(validate_storage_limit(1), Ok(1));
        assert_eq!(validate_storage_limit(MAX_PAGE_SIZE), Ok(MAX_PAGE_SIZE));
        assert_eq!(
            validate_storage_limit(MAX_PAGE_SIZE + 1),
            Err(PageSizeError::AboveMax(MAX_PAGE_SIZE + 1))
        );
    }

    fn page_of(fetched: Vec<&'static str>, limit: usize) -> Page<&'static str> {
        Page::from_overfetch(fetched, limit, |id| join_key_fields(&["t", id]))
    }

    #[test]
    fn exactly_limit_items_have_no_next() {
        let page = page_of(vec!["a", "b"], 2);
        assert_eq!(page.items, ["a", "b"]);
        assert_eq!(page.next, None);
    }

    #[test]
    fn limit_plus_one_truncates_and_sets_next_from_last_kept() {
        let page = page_of(vec!["a", "b", "c"], 2);
        assert_eq!(page.items, ["a", "b"]);
        let key = decode_token(&page.next.unwrap(), MAX).unwrap().unwrap();
        assert_eq!(split_key_fields(&key, 2).unwrap(), ["t", "b"]);
    }

    #[test]
    fn empty_and_short_pages_have_no_next() {
        assert_eq!(
            page_of(vec![], 2),
            Page {
                items: vec![],
                next: None
            }
        );
        assert_eq!(page_of(vec!["a"], 2).next, None);
        assert_eq!(overfetch_limit(2), 3);
        assert_eq!(overfetch_limit(usize::MAX), usize::MAX);
    }
}
